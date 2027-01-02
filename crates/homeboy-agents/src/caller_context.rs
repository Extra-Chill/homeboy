//! Caller ownership and display attribution captured before task transport or detachment.
use homeboy_core::{Error, Result};
use serde_json::{json, Value};

pub fn capture(context: Value) -> Result<Value> {
    capture_with_environment(
        context,
        std::env::var("HOMEBOY_CALLER_CONTEXT").ok().as_deref(),
        std::env::var("HOMEBOY_REQUESTER").ok().as_deref(),
        std::env::var("HOMEBOY_AGENT").ok().as_deref(),
    )
}

pub(crate) fn has_environment() -> bool {
    [
        "HOMEBOY_CALLER_CONTEXT",
        "HOMEBOY_REQUESTER",
        "HOMEBOY_AGENT",
    ]
    .into_iter()
    .any(|key| std::env::var(key).is_ok_and(|value| !value.is_empty()))
}

/// Caller checkout on a dispatch request (not a persisted run record).
pub(crate) fn caller_workspace(request: &Value) -> Option<&Value> {
    request
        .get("caller_workspace")
        .filter(|value| !value.is_null())
}

pub(crate) fn declares_caller_workspace(request: &Value) -> bool {
    request.get("caller_workspace").is_some()
}

pub(crate) fn put_caller_workspace(request: &mut Value, workspace: Value) {
    request["caller_workspace"] = workspace;
}

/// A child execution keeps the controller-owned checkout and original caller,
/// independently of the worker's execution directory or ambient shell owner.
pub fn inherit_ownership(target: &mut Value, source: &Value) {
    for field in ["client_context", "caller_workspace"] {
        if target.get(field).is_none() {
            if let Some(value) = source.get(field) {
                target[field] = value.clone();
            }
        }
    }
}

fn capture_with_environment(
    mut context: Value,
    caller: Option<&str>,
    requester: Option<&str>,
    agent: Option<&str>,
) -> Result<Value> {
    if context.is_null() {
        context = json!({});
    }
    let object = context.as_object_mut().ok_or_else(|| {
        Error::validation_invalid_argument(
            "client_context",
            "Caller context must be a JSON object",
            None,
            None,
        )
    })?;
    for (field, ambient, description) in [
        ("requester", requester, "opaque requester"),
        ("agent", agent, "agent display name"),
    ] {
        if !object.contains_key(field) {
            if let Some(value) = ambient.filter(|value| !value.is_empty()) {
                object.insert(field.into(), json!(value));
            }
        }
        if object.get(field).is_some_and(|value| {
            !value.as_str().is_some_and(|value| {
                !value.is_empty() && value.len() <= 512 && !value.contains(['\r', '\n'])
            })
        }) {
            return Err(Error::validation_invalid_argument(
                field,
                format!("Use a single-line {description} of at most 512 bytes"),
                None,
                None,
            ));
        }
    }
    if !object.contains_key("caller_context") {
        if let Some(caller) = caller.filter(|value| !value.trim().is_empty()) {
            if caller.len() > 512 {
                return Err(Error::validation_invalid_argument(
                    "caller_context",
                    "Caller reference exceeds 512 bytes",
                    None,
                    None,
                ));
            }
            object.insert("caller_context".into(), json!(caller));
        }
    }
    if let Some(caller) = object.get("caller_context") {
        if !caller
            .as_str()
            .is_some_and(|value| !value.is_empty() && value.len() <= 512)
        {
            return Err(Error::validation_invalid_argument(
                "caller_context",
                "Use a non-empty opaque caller reference of at most 512 bytes",
                None,
                None,
            ));
        }
    }
    Ok(context)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn captures_attribution_environment_without_caller() {
        let _lock = homeboy_core::test_support::env_lock();
        let _requester =
            homeboy_core::test_support::EnvVarGuard::set("HOMEBOY_REQUESTER", "opaque-user:42");
        let _caller = homeboy_core::test_support::EnvVarGuard::unset("HOMEBOY_CALLER_CONTEXT");
        for (name, valid) in [
            ("Franklin".into(), true),
            ("é".repeat(256), true),
            ("é".repeat(257), false),
            ("Franklin\nPi".into(), false),
        ] {
            let _agent = homeboy_core::test_support::EnvVarGuard::set("HOMEBOY_AGENT", &name);
            let context = capture(json!({}));
            if valid {
                assert_eq!(
                    context.unwrap(),
                    json!({"requester": "opaque-user:42", "agent": name})
                );
            } else {
                assert!(context.is_err());
            }
        }
    }

    #[test]
    fn attribution_survives_serialization_and_worker_handoff() {
        let context = capture_with_environment(
            json!({}),
            Some("owner"),
            Some("opaque-user:42"),
            Some("Franklin"),
        )
        .unwrap();
        let source = json!({"client_context": context});
        let serialized = serde_json::to_string(&source).unwrap();
        let source: Value = serde_json::from_str(&serialized).unwrap();
        let mut worker = json!({});
        inherit_ownership(&mut worker, &source);
        let recaptured = capture_with_environment(
            worker["client_context"].clone(),
            Some("worker"),
            Some("different-user"),
            Some("different-agent"),
        )
        .unwrap();
        assert_eq!(recaptured, context);
    }

    #[test]
    fn active_scope_caller_capture_preserves_original_owner() {
        let first =
            capture_with_environment(json!({"other": true}), Some("source-A"), None, None).unwrap();
        assert_eq!(first["caller_context"], "source-A");
        assert_eq!(
            capture_with_environment(first.clone(), Some("retry-B"), None, None).unwrap(),
            first
        );
        assert_eq!(
            capture_with_environment(json!({}), None, None, None).unwrap(),
            json!({})
        );
        assert!(capture_with_environment(json!({"caller_context": 12}), None, None, None).is_err());
    }
}
