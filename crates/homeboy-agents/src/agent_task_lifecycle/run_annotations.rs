//! Diagnostic, provenance and presentation notes stored on a run record.
//!
//! [`RunAnnotation`] is the only list of keys this build can write. Stored
//! keys it does not name (older runs, keys kept for older processes) are read
//! and written back unchanged. State that decides anything belongs in a typed
//! record field instead. The two that still live in this JSON, the notification route
//! and the runner's resource-guard stop, have no enum entry: they are sealed
//! like those fields, and only a typed transition can write them.

use homeboy_core::notification_route::{NotificationRoute, NOTIFICATION_ROUTE_METADATA_KEY};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{AgentTaskRunRecord, SealedWrite};

macro_rules! run_annotations {
    ($($name:ident => $key:expr,)*) => {
        /// A note a run record can carry.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum RunAnnotation { $($name,)* }

        impl RunAnnotation {
            /// The stored metadata key.
            pub const fn key(self) -> &'static str {
                match self { $(Self::$name => $key,)* }
            }
        }
    };
}

run_annotations! {
    ActivityContext => "activity_context",
    ActivityContexts => "activity_contexts",
    AgentNoChangeReason => "agent_no_change_reason",
    Branch => "branch",
    ControllerRuntime => homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY,
    CookGateOverlapWarning => "cook_gate_overlap_warning",
    CookObserverEvents => "cook_observer_events",
    CookResourceTimeline => "cook_resource_timeline",
    CookSupervisionEvents => "cook_supervision_events",
    FinalizationError => "finalization_error",
    LabHostTelemetry => homeboy_lab_contract::LAB_HOST_TELEMETRY_KEY,
    LabIdentityFallback => "lab_identity_fallback",
    LabStagingControllerFailure => "lab_staging_controller_failure",
    LabStagingDiagnostic => "lab_staging_diagnostic",
    ManagedServiceCleanup => "managed_service_cleanup",
    NotificationResolution => homeboy_core::notification_route::NOTIFICATION_RESOLUTION_METADATA_KEY,
    RecoveredFrom => "recovered_from",
}

/// The stored metadata object. Only this module can change it, so no caller
/// can write a key outside [`RunAnnotation`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct RunAnnotations(Value);

impl RunAnnotations {
    pub(super) fn is_null(&self) -> bool {
        self.0.is_null()
    }

    fn object(&mut self) -> &mut serde_json::Map<String, Value> {
        if !self.0.is_object() {
            self.0 = json!({});
        }
        self.0.as_object_mut().expect("metadata object")
    }
}

/// A submission always stores an object, which is where `run_exchange` puts the
/// fields it serves to older controllers.
impl FromIterator<(RunAnnotation, Value)> for RunAnnotations {
    fn from_iter<T: IntoIterator<Item = (RunAnnotation, Value)>>(annotations: T) -> Self {
        Self(Value::Object(
            annotations
                .into_iter()
                .map(|(annotation, value)| (annotation.key().to_string(), value))
                .collect(),
        ))
    }
}

impl AgentTaskRunRecord {
    /// The stored metadata, including keys this build does not know.
    pub fn metadata(&self) -> &Value {
        &self.metadata.0
    }

    pub fn annotation(&self, annotation: RunAnnotation) -> Option<&Value> {
        self.metadata.0.get(annotation.key())
    }

    /// The first task's URL in the plan this run was submitted with. `None`
    /// means the row does not say (an older run, or a plan without a task
    /// URL), not that the run has no task.
    pub(crate) fn submitted_task_url(&self) -> Option<&str> {
        self.annotation(RunAnnotation::ActivityContext)?["task_url"].as_str()
    }

    pub fn annotate(&mut self, annotation: RunAnnotation, value: Value) {
        self.metadata
            .object()
            .insert(annotation.key().to_string(), value);
    }

    /// Append to an annotation holding a list, keeping its newest `limit`.
    pub(crate) fn append_annotation(
        &mut self,
        annotation: RunAnnotation,
        entries: impl IntoIterator<Item = Value>,
        limit: usize,
    ) {
        let list = self
            .metadata
            .object()
            .entry(annotation.key())
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .expect("the annotation is an array");
        list.extend(entries);
        list.drain(..list.len().saturating_sub(limit));
    }

    /// Bind the route that decides where the run's notifications go.
    pub(crate) fn set_notification_route(&mut self, _: &SealedWrite, route: &NotificationRoute) {
        route.insert_into_metadata(&mut self.metadata.0);
    }

    pub(super) fn keep_notification_route_from(&mut self, stored: &Self) {
        let metadata = self.metadata.object();
        match stored.metadata().get(NOTIFICATION_ROUTE_METADATA_KEY) {
            Some(route) => metadata.insert(NOTIFICATION_ROUTE_METADATA_KEY.into(), route.clone()),
            None => metadata.remove(NOTIFICATION_ROUTE_METADATA_KEY),
        };
    }

    pub fn notification_route(&self) -> Option<NotificationRoute> {
        NotificationRoute::from_metadata(&self.metadata.0)
    }

    /// Keep a resource-guard stop found in a runner result. It decides whether
    /// the attempt is retried; see [`AgentTaskRunRecord::resource_guard_stop`].
    pub(crate) fn record_runner_guard_diagnostic(&mut self, _: &SealedWrite, result: &Value) {
        homeboy_core::api_jobs::record_runner_guard_diagnostic(self.metadata.object(), result);
    }

    /// Seed or corrupt stored metadata, including keys no build writes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn metadata_for_test(&mut self) -> &mut Value {
        &mut self.metadata.0
    }
}
