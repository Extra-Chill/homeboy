//! Rig-side implementation of core's rig provider hooks.
//!
//! Supplies rig data to core's HTTP API and scope resolution, and the built-in
//! command-step PATH, so those core surfaces work without depending on the rig
//! subsystem directly.

use std::path::Path;

use homeboy_core::component::{self, Component};
use homeboy_core::paths;
use homeboy_core::rig_provider::{register_rig_provider, RigProvider};
use homeboy_core::Result;
use serde_json::{json, Value};

struct RigProviderImpl;

impl RigProvider for RigProviderImpl {
    fn rig_list_json(&self) -> Result<Value> {
        Ok(json!(crate::list(&paths::homeboy()?)?))
    }

    fn rig_show_json(&self, id: &str) -> Result<Value> {
        Ok(json!(crate::load(&paths::homeboy()?, id)?))
    }

    fn rig_check_json(&self, id: &str) -> Result<Value> {
        let rig = crate::load(&paths::homeboy()?, id)?;
        Ok(json!(crate::runner::run_check(&rig)?))
    }

    fn rig_ids(&self) -> Result<Vec<String>> {
        Ok(crate::list(&paths::homeboy()?)?
            .into_iter()
            .map(|rig| rig.id)
            .collect())
    }

    fn resolve_rig_component_records(&self, rig_id: &str) -> Result<Vec<Component>> {
        let spec = crate::load(&paths::homeboy()?, rig_id)?;
        let mut components = Vec::new();
        for (component_id, component_spec) in spec.components.iter() {
            let local_path = crate::expand::expand_vars(&spec, &component_spec.path);
            let mut component = component::discover_from_portable(Path::new(&local_path))
                .or_else(|| component::load(component_id).ok())
                .unwrap_or_default();
            component.id = component_id.clone();
            component.local_path = local_path;
            if component.remote_url.is_none() {
                component.remote_url = component_spec.remote_url.clone();
            }
            if component.extensions.is_none() {
                component.extensions = component_spec.extensions.clone();
            }
            components.push(component);
        }
        components.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(components)
    }
}

/// Register the rig providers so core's HTTP API and scope resolution work
/// without depending on the rig subsystem.
pub fn register() {
    register_rig_provider(Box::new(RigProviderImpl));
}
