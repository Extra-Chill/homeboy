//! Canonical ledger projection for `runs logs` and control-plane events.

use super::*;

pub fn logs(run_id: &str) -> Result<homeboy_control_plane_contract::ControlPlaneEventPage> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    logs_in_store(&lifecycle_store, run_id)
}

pub fn logs_from_cursor(
    run_id: &str,
    cursor: Option<&homeboy_control_plane_contract::EventCursor>,
    from_start: bool,
    include_heartbeats: bool,
) -> Result<homeboy_control_plane_contract::ControlPlaneEventPage> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    let (run, events) = event_stream_in_store(&store, run_id, true)?;
    crate::orchestration::event_page_with_filter(run, events, cursor, !from_start, |event| {
        include_heartbeats || !homeboy_core::observation::is_log_heartbeat(&event.kind, &event.data)
    })
    .map_err(|error| Error::validation_invalid_argument("cursor", error.message, None, None))
}

/// [`logs`] against explicitly injected durable lifecycle roots.
pub fn logs_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<homeboy_control_plane_contract::ControlPlaneEventPage> {
    event_page_in_store(lifecycle_store, run_id, None)
}

pub fn control_plane_events_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    cursor: Option<&homeboy_control_plane_contract::EventCursor>,
) -> std::result::Result<
    homeboy_control_plane_contract::ControlPlaneEventPage,
    homeboy_control_plane_contract::ControlPlaneError,
> {
    let (run, events) = event_stream_in_store(lifecycle_store, run_id, false)
        .map_err(control_plane_event_read_error)?;
    crate::orchestration::event_page(run, events, cursor)
}

pub fn control_plane_event_retention_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> std::result::Result<
    homeboy_control_plane_contract::ControlPlaneEventRetention,
    homeboy_control_plane_contract::ControlPlaneError,
> {
    let (run, events) = event_stream_in_store(lifecycle_store, run_id, false)
        .map_err(control_plane_event_read_error)?;
    crate::orchestration::event_retention(run, &events)
}

fn event_page_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    cursor: Option<&homeboy_control_plane_contract::EventCursor>,
) -> Result<homeboy_control_plane_contract::ControlPlaneEventPage> {
    control_plane_events_in_store(lifecycle_store, run_id, cursor).map_err(|error| {
        match error.class {
            homeboy_control_plane_contract::ControlPlaneErrorClass::Unavailable => {
                Error::internal_unexpected(error.message)
            }
            _ => Error::validation_invalid_argument("cursor", error.message, None, None),
        }
    })
}

fn event_stream_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    include_history: bool,
) -> Result<(
    homeboy_control_plane_contract::RunId,
    Vec<homeboy_control_plane_contract::ControlPlaneEvent>,
)> {
    let run_id = resolve_cook_reader_run_id_in_store(lifecycle_store, run_id)?;
    let record = lifecycle_store.read_record_bounded(&run_id)?;
    let run = homeboy_control_plane_contract::RunId::new(&record.run_id).map_err(|error| {
        Error::validation_invalid_argument(
            "run_id",
            error.to_string(),
            Some(record.run_id.clone()),
            None,
        )
    })?;
    let store = lifecycle_store.open_observation_readonly()?;
    let events = if include_history {
        store.control_plane_log_stream(&run)?
    } else {
        store.control_plane_event_stream(&run)?
    }
    .unwrap_or_default();
    Ok((run, events))
}

fn control_plane_event_read_error(
    error: Error,
) -> homeboy_control_plane_contract::ControlPlaneError {
    if error.code == homeboy_core::ErrorCode::ValidationInvalidArgument
        && error.message.contains("not found")
    {
        homeboy_control_plane_contract::ControlPlaneError::not_found(error.attributed_message())
    } else {
        homeboy_control_plane_contract::ControlPlaneError::unavailable(error.attributed_message())
    }
}
