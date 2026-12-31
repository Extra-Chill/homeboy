//! Resolve run-scoped notification routes at admission.
//!
//! Installed resolvers own the interpretation of their inherited caller
//! context and return a small, versioned JSON result.

use homeboy_engine_primitives::bounded_io::{read_bounded, BoundedRead, CaptureMode};
use std::{
    io::Write,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use homeboy_error::{Error, Result};
use homeboy_extension_contract::{
    NotificationRouteResolverConfig, NotificationRouteResolverRequest,
    NotificationRouteResolverResponse, NotificationRouteResolverStatus,
    NOTIFICATION_ROUTE_RESOLVER_REQUEST_SCHEMA, NOTIFICATION_ROUTE_RESOLVER_SCHEMA,
};

use crate::{
    extension::catalog::load_notification_catalog,
    notification_route::{NotificationRoute, NotificationRouteResolution},
};

const AMBIENT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);
const RESOLVER_OUTPUT_LIMIT: usize = 16 * 1024;
const MAX_MISSING_CONTEXT_FIELDS: usize = 32;

/// Ask the configured default transport's resolver for a route, or discover
/// among installed resolvers if the default has no installed resolver. One
/// match is selected; zero retains route-less behavior. Discovery has one aggregate
/// deadline, so optional resolvers cannot delay durable submission per install.
/// A resolver that cannot start or exceeds that deadline is skipped with a
/// bounded diagnostic; malformed, invalid, and ambiguous results fail closed.
pub fn resolve_installed() -> Result<Option<NotificationRoute>> {
    Ok(resolve_installed_with_evidence()?.route)
}

/// Resolve installed extension routes while retaining safe admission evidence.
pub fn resolve_installed_with_evidence() -> Result<ResolvedNotificationRoute> {
    resolve_installed_with_timeout(AMBIENT_DISCOVERY_TIMEOUT)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedNotificationRoute {
    pub route: Option<NotificationRoute>,
    pub evidence: NotificationRouteResolution,
}

fn resolve_installed_with_timeout(timeout: Duration) -> Result<ResolvedNotificationRoute> {
    let catalog = load_notification_catalog()?;
    let default = crate::defaults::load_config()
        .notifications
        .default_transport;
    let default_resolver = default
        .as_deref()
        .and_then(|id| catalog.declared_transport(id).ok())
        .and_then(|(_, transport)| transport.route_resolver.as_ref().map(|_| &transport.id));
    let mut matches = Vec::new();
    let mut missing_context = Vec::new();
    let mut resolver_transports = Vec::new();
    let started = Instant::now();
    for extension in &catalog.manifests {
        for transport in &extension.notification_transports {
            if default_resolver.is_some_and(|id| id != &transport.id) {
                continue;
            }
            let Some(resolver) = &transport.route_resolver else {
                continue;
            };
            let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
                ambient_discovery_warning("notification route resolver discovery timed out");
                return select_match(matches, resolver_transports, missing_context);
            };
            match invoke(
                resolver,
                &transport.id,
                extension.extension_path.as_deref().unwrap_or_default(),
                remaining,
            ) {
                Ok(ResolverResult::Matched(route)) => matches.push(route),
                Ok(ResolverResult::Unmatched {
                    missing_context: missing,
                }) => {
                    resolver_transports.push(transport.id.clone());
                    missing_context.extend(missing);
                }
                Err(InvokeError::Optional(message)) => {
                    ambient_discovery_warning(message);
                    if started.elapsed() >= timeout {
                        return select_match(matches, resolver_transports, missing_context);
                    }
                }
                Err(InvokeError::Fatal(error)) => return Err(error),
            }
        }
    }
    select_match(matches, resolver_transports, missing_context)
}

fn select_match(
    mut matches: Vec<NotificationRoute>,
    resolver_transports: Vec<String>,
    mut missing_context: Vec<String>,
) -> Result<ResolvedNotificationRoute> {
    match matches.len() {
        0 => {
            missing_context.sort();
            missing_context.dedup();
            let mut evidence = NotificationRouteResolution::new("route_less");
            evidence.resolver_transport =
                (resolver_transports.len() == 1).then(|| resolver_transports[0].clone());
            evidence.missing_context = missing_context;
            Ok(ResolvedNotificationRoute {
                route: None,
                evidence,
            })
        }
        1 => {
            let route = matches.pop();
            let mut evidence = NotificationRouteResolution::new("resolver");
            evidence.transport = route.as_ref().map(|route| route.transport.clone());
            evidence.resolver_transport = evidence.transport.clone();
            Ok(ResolvedNotificationRoute { route, evidence })
        }
        _ => Err(resolver_error(
            "more than one installed notification route resolver matched",
        )),
    }
}

/// Resolve explicit or propagated context first, then the invoking session.
pub fn resolve_from_cli_or_env_with_evidence(
    cli_transport: Option<&str>,
    cli_route: Option<&str>,
) -> Result<ResolvedNotificationRoute> {
    use crate::{notification_route::NotificationRouteContext, notify_session};

    let context = crate::notification_route::from_cli_or_env(cli_transport, cli_route)
        .map_err(with_invalid_resolution_evidence)?;
    let mut resolved = match context {
        NotificationRouteContext::Route(mut route) => {
            // Only argv is operator input. A propagated environment route was
            // validated by the ancestor that bound it, and a child such as a
            // gate may run in a home without that transport installed.
            if route.transport == notify_session::TRANSPORT {
                notify_session::validate_thread(&route.route)
                    .map_err(with_invalid_resolution_evidence)?;
            } else if cli_transport.is_some() {
                let catalog =
                    load_notification_catalog().map_err(with_invalid_resolution_evidence)?;
                let (_, declared) = catalog
                    .declared_transport(&route.transport)
                    .map_err(with_invalid_resolution_evidence)?;
                route.transport = declared.id.clone();
                reject_route_the_transport_rejects(&route)
                    .map_err(with_invalid_resolution_evidence)?;
            }
            let mut evidence = NotificationRouteResolution::new(if cli_transport.is_some() {
                "explicit"
            } else {
                "environment"
            });
            evidence.transport = Some(route.transport.clone());
            ResolvedNotificationRoute {
                route: Some(route),
                evidence,
            }
        }
        NotificationRouteContext::TransportOnly(transport) => {
            if transport == notify_session::TRANSPORT {
                let route = notify_session::route_from_env()
                    .and_then(|route| {
                        route.ok_or_else(|| {
                            Error::validation_invalid_argument(
                                "notification_route",
                                "the session transport requires a thread ID",
                                None,
                                None,
                            )
                        })
                    })
                    .map_err(with_invalid_resolution_evidence)?;
                let mut evidence = NotificationRouteResolution::new(if cli_transport.is_some() {
                    "explicit"
                } else {
                    "environment"
                });
                evidence.transport = Some(transport);
                ResolvedNotificationRoute {
                    route: Some(route),
                    evidence,
                }
            } else {
                resolve_declared_transport_route(&transport)
                    .map_err(with_invalid_resolution_evidence)?
            }
        }
        NotificationRouteContext::None => {
            if let Some(evidence) = crate::notification_route::propagated_resolution_from_env(None)
                .filter(|evidence| evidence.transport.is_some())
            {
                return Ok(ResolvedNotificationRoute {
                    route: None,
                    evidence,
                });
            }
            let route =
                notify_session::ambient_route().map_err(with_invalid_resolution_evidence)?;
            let mut evidence = NotificationRouteResolution::new(if route.is_some() {
                "session"
            } else {
                "route_less"
            });
            evidence.transport = route.as_ref().map(|route| route.transport.clone());
            ResolvedNotificationRoute { route, evidence }
        }
    };
    if cli_transport.is_none() {
        if let Some(propagated) =
            crate::notification_route::propagated_resolution_from_env(resolved.route.as_ref())
                .filter(|evidence| evidence.transport == resolved.evidence.transport)
        {
            resolved.evidence = propagated;
        }
    }
    Ok(resolved)
}

/// An operator-supplied route the transport itself refuses would be rejected
/// on every delivery for the life of the run. Ask the transport once, at
/// launch, through its dry run. Only a route rejection fails the launch: the
/// route's form does not depend on which host later delivers, whereas
/// credentials and senders do. A transport that exits 0 without confirming the
/// dry run (`status: dry_run`) has not validated the route and is refused too,
/// because it would equally exit 0 silently on every delivery.
fn reject_route_the_transport_rejects(route: &NotificationRoute) -> Result<()> {
    let event = crate::notify::NotifyEvent::run_completed_with_route(
        "notification-route-check",
        "pass",
        Some(route),
    );
    let outcome = crate::notify::dry_run(&event);
    let detail = outcome.error.as_deref().unwrap_or("no detail");
    let message = if let Some(rejection) =
        crate::notify::terminal_rejection_result(outcome.result.as_ref()).filter(|rejection| {
            rejection.reason_code == "invalid_route"
                || rejection.validation_field.as_deref() == Some("route")
        }) {
        format!(
            "notification transport `{}` rejects this route ({}): {detail}",
            route.transport, rejection.reason_code
        )
    } else if outcome.unconfirmed() {
        format!(
            "notification transport `{}` did not validate this route: {detail}",
            route.transport
        )
    } else {
        return Ok(());
    };
    Err(Error::validation_invalid_argument(
        "notification_route",
        message,
        None,
        None,
    ))
}

/// Resolve only the uniquely declared caller-selected transport. No resolver
/// or no match preserves its identity for default delivery; failures are fatal.
fn resolve_declared_transport_route(transport: &str) -> Result<ResolvedNotificationRoute> {
    let catalog = load_notification_catalog()?;
    let (extension, declared) = catalog.declared_transport(transport)?;
    let transport = declared.id.as_str();
    let Some(resolver) = &declared.route_resolver else {
        let mut evidence = NotificationRouteResolution::new("route_less");
        evidence.transport = Some(transport.to_string());
        return Ok(ResolvedNotificationRoute {
            route: None,
            evidence,
        });
    };
    match invoke(
        resolver,
        transport,
        extension.extension_path.as_deref().unwrap_or_default(),
        AMBIENT_DISCOVERY_TIMEOUT,
    ) {
        Ok(ResolverResult::Matched(route)) => {
            let mut evidence = NotificationRouteResolution::new("resolver");
            evidence.transport = Some(route.transport.clone());
            evidence.resolver_transport = Some(route.transport.clone());
            Ok(ResolvedNotificationRoute {
                route: Some(route),
                evidence,
            })
        }
        Ok(ResolverResult::Unmatched { missing_context }) => {
            let mut evidence = NotificationRouteResolution::new("route_less");
            evidence.transport = Some(transport.to_string());
            evidence.resolver_transport = Some(transport.to_string());
            evidence.missing_context = missing_context;
            Ok(ResolvedNotificationRoute {
                route: None,
                evidence,
            })
        }
        Err(InvokeError::Optional(message)) => Err(resolver_error(message)),
        Err(InvokeError::Fatal(error)) => Err(error),
    }
}

enum InvokeError {
    Optional(&'static str),
    Fatal(Error),
}

enum ResolverResult {
    Matched(NotificationRoute),
    Unmatched { missing_context: Vec<String> },
}

fn invoke(
    resolver: &NotificationRouteResolverConfig,
    transport: &str,
    extension_path: &str,
    timeout: Duration,
) -> std::result::Result<ResolverResult, InvokeError> {
    let argv: Vec<String> = resolver
        .command
        .iter()
        .map(|arg| arg.replace("{extension_path}", extension_path))
        .collect();
    let program = argv.first().expect("validated resolver command");
    let request = serde_json::to_vec(&NotificationRouteResolverRequest {
        schema: NOTIFICATION_ROUTE_RESOLVER_REQUEST_SCHEMA.to_string(),
        transport: transport.to_string(),
    })
    .expect("resolver request is serializable");
    let mut command = Command::new(program);
    command
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|_| {
        InvokeError::Optional("could not start an installed notification route resolver")
    })?;
    if child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(&request)
        .is_err()
    {
        terminate(&mut child, None);
        return Err(InvokeError::Fatal(resolver_error(
            "could not send the resolver request",
        )));
    }
    let stdout = child.stdout.take().expect("piped stdout");
    let reader = thread::spawn(move || {
        read_bounded(stdout, RESOLVER_OUTPUT_LIMIT, CaptureMode::DrainPrefix)
    });
    let started = Instant::now();
    let status = loop {
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(_) => {
                terminate(&mut child, Some(reader));
                return Err(InvokeError::Fatal(resolver_error(
                    "could not wait for a notification route resolver",
                )));
            }
        };
        if let Some(status) = status {
            // A resolver parent can exit while a descendant retains stdout.
            // Reap its group before joining the reader so that cannot bypass
            // the aggregate deadline by withholding EOF.
            kill_process_group(&mut child);
            break status;
        }
        if started.elapsed() >= timeout {
            terminate(&mut child, Some(reader));
            return Err(InvokeError::Optional(
                "notification route resolver discovery timed out",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    };
    let capture = reader
        .join()
        .ok()
        .and_then(std::io::Result::ok)
        .ok_or_else(|| {
            InvokeError::Fatal(resolver_error(
                "notification route resolver output reader failed",
            ))
        })?;
    if capture.truncated {
        return Err(InvokeError::Fatal(resolver_error(
            "notification route resolver output exceeded its limit",
        )));
    }
    if !status.success() {
        return Err(InvokeError::Fatal(resolver_error(
            "notification route resolver exited unsuccessfully",
        )));
    }
    let response: NotificationRouteResolverResponse = serde_json::from_slice(&capture.bytes)
        .map_err(|_| {
            InvokeError::Fatal(resolver_error(
                "notification route resolver returned malformed output",
            ))
        })?;
    if response.schema != NOTIFICATION_ROUTE_RESOLVER_SCHEMA {
        return Err(InvokeError::Fatal(resolver_error(
            "notification route resolver returned an unsupported schema",
        )));
    }
    if response.missing_context.len() > MAX_MISSING_CONTEXT_FIELDS
        || response
            .missing_context
            .iter()
            .any(|field| !valid_context_field_name(field))
    {
        return Err(InvokeError::Fatal(resolver_error(
            "notification route resolver returned invalid missing context field names",
        )));
    }
    match (response.status, response.route) {
        (NotificationRouteResolverStatus::Unmatched, None) => Ok(ResolverResult::Unmatched {
            missing_context: response.missing_context,
        }),
        (NotificationRouteResolverStatus::Matched, Some(route))
            if response.missing_context.is_empty() =>
        {
            NotificationRoute::new(transport, route)
                .map(ResolverResult::Matched)
                .map_err(|_| {
                    InvokeError::Fatal(resolver_error(
                        "notification route resolver returned an invalid route",
                    ))
                })
        }
        _ => Err(InvokeError::Fatal(resolver_error(
            "notification route resolver returned an invalid result shape",
        ))),
    }
}

fn valid_context_field_name(field: &str) -> bool {
    !field.is_empty()
        && field.len() <= 128
        && field
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn terminate(
    child: &mut std::process::Child,
    reader: Option<thread::JoinHandle<std::io::Result<BoundedRead>>>,
) {
    kill_process_group(child);
    let _ = child.wait();
    if let Some(reader) = reader {
        let _ = reader.join();
    }
}

/// Kill the resolver's whole process group so grandchildren cannot retain its
/// stdout pipe after the aggregate deadline has expired.
#[cfg(unix)]
fn kill_process_group(child: &mut std::process::Child) {
    if child.id() <= i32::MAX as u32 {
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    } else {
        let _ = child.kill();
    }
}

#[cfg(not(unix))]
fn kill_process_group(child: &mut std::process::Child) {
    let _ = child.kill();
}

fn ambient_discovery_warning(message: &str) {
    eprintln!("Warning: {message}; continuing without an ambient notification route.");
}

fn resolver_error(message: &str) -> Error {
    with_invalid_resolution_evidence(Error::validation_invalid_argument(
        "notification_route_resolver",
        message,
        None,
        None,
    ))
}

fn with_invalid_resolution_evidence(mut error: Error) -> Error {
    if let Some(details) = error.details.as_object_mut() {
        details.insert(
            "notification_resolution".to_string(),
            serde_json::to_value(NotificationRouteResolution::new("invalid"))
                .expect("notification resolution is serializable"),
        );
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn install_resolver(id: &str, command: &str) {
        install_resolver_command(id, vec!["sh", "-c", command]);
    }

    #[cfg(unix)]
    fn install_resolver_command(id: &str, command: Vec<&str>) {
        let mut manifest: homeboy_extension_contract::ExtensionManifest =
            serde_json::from_value(serde_json::json!({
                "name": "Resolver test",
                "version": "1.0.0",
                "notification_transports": [{
                    "id": "synthetic.completed",
                    "command": crate::test_support::confirming_transport_command(),
                    "route_resolver": { "command": command }
                }]
            }))
            .unwrap();
        manifest.id = id.to_string();
        crate::config::save(&manifest).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn selects_one_transport_neutral_resolver_match() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver("resolver-test", "request=$(cat); [ \"$request\" = '{\"schema\":\"homeboy/notification-route-resolver-request/v1\",\"transport\":\"synthetic.completed\"}' ] || exit 9; printf '%s' '{\"schema\":\"homeboy/notification-route-resolver/v1\",\"status\":\"matched\",\"route\":\"opaque-thread\"}'");
            assert_eq!(
                resolve_installed().unwrap(),
                Some(NotificationRoute::new("synthetic.completed", "opaque-thread").unwrap())
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn ambient_start_failures_preserve_route_less_behavior() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver_command("resolver-test", vec!["/definitely/not/a/resolver"]);
            assert_eq!(resolve_installed().unwrap(), None);
        });
    }

    #[cfg(unix)]
    #[test]
    fn malformed_and_oversized_results_fail_closed() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver("resolver-test", "cat >/dev/null; printf not-json");
            assert!(resolve_installed()
                .unwrap_err()
                .to_string()
                .contains("malformed"));
        });
        crate::test_support::with_isolated_home(|_| {
            install_resolver("resolver-test", "cat >/dev/null; yes x | head -c 20000");
            assert!(resolve_installed()
                .unwrap_err()
                .to_string()
                .contains("exceeded"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn ambiguity_and_invalid_routes_fail_closed() {
        crate::test_support::with_isolated_home(|_| {
            let matched = "cat >/dev/null; printf '%s' '{\"schema\":\"homeboy/notification-route-resolver/v1\",\"status\":\"matched\",\"route\":\"route\"}'";
            install_resolver("resolver-one", matched);
            install_resolver("resolver-two", matched);
            assert!(resolve_installed()
                .unwrap_err()
                .to_string()
                .contains("more than one"));
        });
        crate::test_support::with_isolated_home(|_| {
            install_resolver("resolver-test", "cat >/dev/null; printf '%s' '{\"schema\":\"homeboy/notification-route-resolver/v1\",\"status\":\"matched\",\"route\":\"token=secret\"}'");
            assert!(resolve_installed()
                .unwrap_err()
                .to_string()
                .contains("invalid route"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn ambient_discovery_uses_one_deadline_and_reaps_process_groups() {
        crate::test_support::with_isolated_home(|home| {
            let marker = home.path().join("resolver-descendant-ran");
            let command = format!("(sleep 1; touch {}) & wait", marker.display());
            install_resolver("resolver-one", &command);
            install_resolver("resolver-two", "sleep 1");
            let started = Instant::now();
            assert_eq!(
                resolve_installed_with_timeout(Duration::from_millis(100))
                    .unwrap()
                    .route,
                None
            );
            assert!(started.elapsed() < Duration::from_millis(500));
            thread::sleep(Duration::from_secs(1));
            assert!(!marker.exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn explicit_route_wins_without_invoking_a_resolver() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver("resolver-test", "sleep 3");
            let _thread = crate::test_support::EnvVarGuard::set(
                "HOMEBOY_SESSION_THREAD_ID",
                "ambient-thread",
            );
            let _sender = crate::test_support::EnvVarGuard::set(
                "HOMEBOY_SESSION_SEND_COMMAND",
                "unused-sender",
            );
            let started = Instant::now();
            let route = resolve_from_cli_or_env_with_evidence(
                Some("synthetic.completed"),
                Some("chosen-route"),
            )
            .expect("explicit route is valid");
            assert!(started.elapsed() < Duration::from_secs(1));
            assert_eq!(
                route.route,
                Some(NotificationRoute::new("synthetic.completed", "chosen-route").unwrap())
            );
            assert_eq!(route.evidence.classification, "explicit");
            assert_eq!(
                route.evidence.transport.as_deref(),
                Some("synthetic.completed")
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn transport_only_consults_that_transports_own_resolver() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver("resolver-test", "cat >/dev/null; printf '%s' '{\"schema\":\"homeboy/notification-route-resolver/v1\",\"status\":\"matched\",\"route\":\"derived-route\"}'");
            let resolution =
                resolve_from_cli_or_env_with_evidence(Some("synthetic.completed"), None)
                    .expect("transport-only resolves");
            assert_eq!(
                resolution.route,
                Some(NotificationRoute::new("synthetic.completed", "derived-route").unwrap())
            );
            assert_eq!(resolution.evidence.classification, "resolver");
        });
    }

    #[cfg(unix)]
    #[test]
    fn transport_only_with_an_unmatched_resolver_still_delivers_route_less() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver("resolver-test", "cat >/dev/null; printf '%s' '{\"schema\":\"homeboy/notification-route-resolver/v1\",\"status\":\"unmatched\"}'");
            let resolution =
                resolve_from_cli_or_env_with_evidence(Some("synthetic.completed"), None)
                    .expect("route-less delivery is still permitted");
            assert_eq!(resolution.route, None);
            assert_eq!(resolution.evidence.classification, "route_less");
            assert_eq!(
                resolution.evidence.transport.as_deref(),
                Some("synthetic.completed")
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn explicit_route_the_transport_rejects_fails_at_launch() {
        crate::test_support::with_isolated_home(|_| {
            // A transport that rejects any route but `thread:<id>`, and
            // would record a send if it ever made one.
            let script = r#"case " $* " in *" --dry-run "*) ;; *) touch "$HOME/sent";; esac
case " $* " in *" --route thread:"*) printf '%s' '{"schema":"homeboy/notification-transport-result/v1","status":"dry_run","attempts":0}';;
*) printf '%s' '{"schema":"homeboy/notification-transport-result/v1","status":"rejected","attempts":0,"terminal_rejection":{"schema":"homeboy/notification-transport-rejection/v1","reason_code":"invalid_route","validation_field":"route"}}'; exit 2;; esac"#;
            install_transport_command("transport-test", vec!["sh", "-c", script, "sh"]);
            let error =
                resolve_from_cli_or_env_with_evidence(Some("synthetic.completed"), Some("42"))
                    .unwrap_err();
            assert!(error.message.contains("invalid_route"), "{}", error.message);
            assert!(error.details["notification_resolution"].is_object());
            let resolved = resolve_from_cli_or_env_with_evidence(
                Some("synthetic.completed"),
                Some("thread:42"),
            )
            .expect("a route the transport accepts launches");
            assert_eq!(resolved.route.unwrap().route, "thread:42");
            let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
            assert!(!home.join("sent").exists(), "the launch check never sends");
        });
    }

    #[cfg(unix)]
    fn install_transport_command(id: &str, command: Vec<&str>) {
        let mut manifest: homeboy_extension_contract::ExtensionManifest =
            serde_json::from_value(serde_json::json!({
                "name": "Transport test",
                "version": "1.0.0",
                "notification_transports": [{ "id": "synthetic.completed", "command": command }]
            }))
            .unwrap();
        manifest.id = id.to_string();
        crate::config::save(&manifest).unwrap();
    }

    #[test]
    fn unknown_explicit_transport_is_rejected_with_installed_ids() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver("resolver-test", "exit 9");
            for route in [None, Some("opaque")] {
                let error =
                    resolve_from_cli_or_env_with_evidence(Some("unknown"), route).unwrap_err();
                assert!(error.message.contains("synthetic.completed"));
                assert!(error.message.contains("unknown"));
            }
        });
    }

    #[test]
    fn propagated_environment_route_is_not_revalidated_in_a_child_home() {
        crate::test_support::with_isolated_home(|_| {
            let _transport = crate::test_support::EnvVarGuard::set(
                "HOMEBOY_NOTIFICATION_TRANSPORT",
                "sample.run-completion",
            );
            let _route = crate::test_support::EnvVarGuard::set(
                "HOMEBOY_NOTIFICATION_ROUTE",
                "sample:v1:thread:1",
            );
            let resolved = resolve_from_cli_or_env_with_evidence(None, None)
                .expect("a propagated route stays usable where its transport is not installed");
            assert_eq!(
                resolved.route.map(|route| route.transport),
                Some("sample.run-completion".to_string())
            );
        });
    }

    #[test]
    fn duplicate_transport_declarations_are_rejected_at_entry() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver("resolver-one", "exit 9");
            install_resolver("resolver-two", "exit 9");
            let error =
                resolve_from_cli_or_env_with_evidence(Some("synthetic.completed"), Some("opaque"))
                    .unwrap_err();
            assert!(error.message.contains("exactly one"));
            assert!(error.message.contains("synthetic.completed"));
        });
    }

    #[test]
    fn explicit_resolution_reports_manifest_load_failure_instead_of_unknown_transport() {
        crate::test_support::with_isolated_home(|_| {
            let root = crate::paths::extensions().unwrap();
            let sample = root.join("sample");
            std::fs::create_dir_all(&sample).unwrap();
            let manifest = sample.join("sample.json");
            std::fs::write(&manifest, "{not json").unwrap();
            for route in [None, Some("opaque")] {
                let error =
                    resolve_from_cli_or_env_with_evidence(Some("sample"), route).unwrap_err();
                assert_eq!(error.details["catalog_root"], root.to_str().unwrap());
                assert!(error.message.contains("manifest_json_malformed"));
                assert!(error.message.contains(manifest.to_str().unwrap()));
                assert!(!error.message.contains("installed transport ids:"));
                assert_eq!(
                    error.details["notification_resolution"]["classification"],
                    "invalid"
                );
            }
            std::fs::write(
                &manifest,
                serde_json::json!({
                    "name": "Sample",
                    "version": "1.0.0",
                    "notification_transports": [{
                        "id": "sample.run-completion",
                        "command": crate::test_support::confirming_transport_command(),
                    }]
                })
                .to_string(),
            )
            .unwrap();
            let resolved = resolve_from_cli_or_env_with_evidence(Some("sample"), Some("opaque"))
                .expect("repairing the same catalog restores admission");
            assert_eq!(resolved.route.unwrap().transport, "sample.run-completion");
            // A broken unrelated extension does not block an installed transport.
            std::fs::create_dir_all(root.join("other")).unwrap();
            std::fs::write(root.join("other/other.json"), "{not json").unwrap();
            let resolved = resolve_from_cli_or_env_with_evidence(Some("sample"), Some("opaque"))
                .expect("an unrelated broken manifest leaves sample admissible");
            assert_eq!(resolved.route.unwrap().transport, "sample.run-completion");
        });
    }

    #[test]
    fn explicit_resolution_reports_empty_and_unreadable_catalogs() {
        crate::test_support::with_isolated_home(|_| {
            let root = crate::paths::extensions().unwrap();
            for route in [None, Some("opaque")] {
                let error =
                    resolve_from_cli_or_env_with_evidence(Some("sample"), route).unwrap_err();
                assert!(error.message.contains("catalog is empty"));
                assert_eq!(error.details["catalog_root"], root.to_str().unwrap());
            }
            std::fs::create_dir_all(root.parent().unwrap()).unwrap();
            std::fs::write(&root, "not a directory").unwrap();
            let error =
                resolve_from_cli_or_env_with_evidence(Some("sample"), Some("opaque")).unwrap_err();
            assert_eq!(error.details["catalog_root"], root.to_str().unwrap());
            assert!(error.details["load_error"]
                .as_str()
                .is_some_and(|s| !s.is_empty()));
            assert!(!error.message.contains("installed transport ids:"));
        });
    }

    #[test]
    fn no_flags_preserves_default_path() {
        crate::test_support::with_isolated_home(|_| {
            let resolution = resolve_from_cli_or_env_with_evidence(None, None).unwrap();
            assert!(resolution.route.is_none());
            assert!(resolution.evidence.transport.is_none());
        });
    }

    #[cfg(unix)]
    #[test]
    fn transport_only_with_a_failing_resolver_is_a_real_error() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver("resolver-test", "cat >/dev/null; printf not-json");
            let error = resolve_from_cli_or_env_with_evidence(Some("synthetic.completed"), None)
                .unwrap_err();
            assert!(error.to_string().contains("malformed"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn unmatched_resolver_reports_safe_missing_caller_context() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver(
                "resolver-test",
                "cat >/dev/null; printf '%s' '{\"schema\":\"homeboy/notification-route-resolver/v1\",\"status\":\"unmatched\",\"missing_context\":[\"CALLER_THREAD_ID\"]}'",
            );
            let resolution = resolve_installed_with_evidence().unwrap();
            assert!(resolution.route.is_none());
            assert_eq!(resolution.evidence.classification, "route_less");
            assert_eq!(
                resolution.evidence.resolver_transport.as_deref(),
                Some("synthetic.completed")
            );
            assert_eq!(resolution.evidence.missing_context, ["CALLER_THREAD_ID"]);
            assert!(serde_json::to_string(&resolution.evidence)
                .unwrap()
                .contains("CALLER_THREAD_ID"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_missing_context_diagnostics_fail_closed() {
        crate::test_support::with_isolated_home(|_| {
            install_resolver(
                "resolver-test",
                "cat >/dev/null; printf '%s' '{\"schema\":\"homeboy/notification-route-resolver/v1\",\"status\":\"unmatched\",\"missing_context\":[\"token=opaque-destination\"]}'",
            );
            let error = resolve_installed_with_evidence().unwrap_err();
            assert!(error.to_string().contains("invalid missing context"));
            assert!(!error.to_string().contains("opaque-destination"));
        });
    }

    /// A route without a transport stays invalid: it names no owner, so there
    /// is nothing here for a resolver to consult.
    #[test]
    fn route_without_transport_evidence_is_invalid() {
        let invalid = resolve_from_cli_or_env_with_evidence(None, Some("route")).unwrap_err();
        assert_eq!(
            invalid.details["notification_resolution"]["classification"],
            "invalid"
        );
    }
}
