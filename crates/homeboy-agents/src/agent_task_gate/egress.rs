//! Declared gate network egress (#20365).
//!
//! A gate that needs an outbound endpoint (a test that fetches from a public
//! host) declares it with `--gate-egress <host[:port]>`. Before a gate is
//! dispatched, [`admit`] probes each endpoint from the gate's placement with a
//! bounded TCP connect: a Lab runner probes through a readiness job, the
//! controller probes itself. An unreachable endpoint makes the placement
//! ineligible: the gate routes to the controller when the Cook's placement
//! allows it, and otherwise ends unavailable before execution, so a placement
//! that cannot reach the host is never judged as candidate code.

use super::*;
use std::net::{TcpStream, ToSocketAddrs};

/// Port an endpoint declared without one connects to.
pub const DEFAULT_EGRESS_PORT: u16 = 443;

/// Wall-clock bound for connecting to one declared endpoint.
pub const EGRESS_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The non-execution stage an egress refusal reports.
pub const EGRESS_ADMISSION_STAGE: &str = "egress_admission";

/// Outbound endpoints a Cook's gates need, and whether an unreachable Lab
/// placement may route them to the controller.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GateEgressPolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<GateEgressEndpoint>,
    /// Set when the gate runner followed a Cook placed with `auto` or
    /// `lab-or-local`: those placements authorize controller execution for a
    /// gate the runner cannot serve. An explicit runner never falls back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_fallback: bool,
}

impl GateEgressPolicy {
    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty() && !self.local_fallback
    }
}

/// One declared outbound endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct GateEgressEndpoint {
    pub host: String,
    pub port: u16,
}

impl std::fmt::Display for GateEgressEndpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(formatter, "[{}]:{}", self.host, self.port)
        } else {
            write!(formatter, "{}:{}", self.host, self.port)
        }
    }
}

impl std::str::FromStr for GateEgressEndpoint {
    type Err = String;

    /// Parse `host`, `host:port`, `[v6]` or `[v6]:port`; the port defaults to 443.
    fn from_str(value: &str) -> std::result::Result<Self, String> {
        let value = value.trim();
        let (host, port) = if let Some(rest) = value.strip_prefix('[') {
            let (host, rest) = rest
                .split_once(']')
                .ok_or_else(|| format!("`{value}` has an unterminated `[` IPv6 host"))?;
            match rest {
                "" => (host, None),
                rest => (
                    host,
                    Some(
                        rest.strip_prefix(':')
                            .ok_or_else(|| format!("`{value}` must be `[host]:port`"))?,
                    ),
                ),
            }
        } else {
            match value.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (value, None),
            }
        };
        let valid_host = !host.is_empty()
            && host
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ':'));
        if !valid_host {
            return Err(format!(
                "`{value}` is not a host name or IP address (expected host[:port])"
            ));
        }
        let port = match port {
            None => DEFAULT_EGRESS_PORT,
            Some(port) => port
                .parse::<u16>()
                .ok()
                .filter(|port| *port > 0)
                .ok_or_else(|| format!("`{port}` is not a TCP port in `{value}`"))?,
        };
        Ok(Self {
            host: host.to_ascii_lowercase(),
            port,
        })
    }
}

/// The observed reachability of one endpoint from one placement.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GateEgressProbe {
    pub endpoint: GateEgressEndpoint,
    /// `local` for the controller, otherwise the Lab runner id.
    pub placement: String,
    pub reachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub elapsed_ms: u64,
}

/// Connect to each endpoint from this host, each bounded by
/// [`EGRESS_PROBE_TIMEOUT`]. Nothing is sent over the connection.
pub fn probe(endpoints: &[GateEgressEndpoint], placement: &str) -> Vec<GateEgressProbe> {
    endpoints
        .iter()
        .map(|endpoint| {
            let started = Instant::now();
            let error = connect(endpoint).err();
            GateEgressProbe {
                endpoint: endpoint.clone(),
                placement: placement.to_string(),
                reachable: error.is_none(),
                error,
                elapsed_ms: started.elapsed().as_millis() as u64,
            }
        })
        .collect()
}

fn connect(endpoint: &GateEgressEndpoint) -> std::result::Result<(), String> {
    let addresses = (endpoint.host.as_str(), endpoint.port)
        .to_socket_addrs()
        .map_err(|error| format!("could not resolve {}: {error}", endpoint.host))?
        .collect::<Vec<_>>();
    let deadline = Instant::now() + EGRESS_PROBE_TIMEOUT;
    let mut last = format!("{} resolved to no address", endpoint.host);
    for address in addresses {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            last = format!("connect timed out after {EGRESS_PROBE_TIMEOUT:?}");
            break;
        }
        match TcpStream::connect_timeout(&address, remaining) {
            Ok(_) => return Ok(()),
            Err(error) => last = format!("{address}: {error}"),
        }
    }
    Err(last)
}

/// Probe from this host and refuse when any endpoint is unreachable. The
/// runner side of a Lab readiness job and controller placement both use it.
pub(crate) fn require_reachable(
    endpoints: &[GateEgressEndpoint],
    placement: &str,
) -> Result<Vec<GateEgressProbe>> {
    let probes = probe(endpoints, placement);
    if probes.iter().all(|probe| probe.reachable) {
        Ok(probes)
    } else {
        Err(unreachable_error(placement, &probes))
    }
}

/// The typed refusal for a placement that cannot reach a declared endpoint.
/// It is a non-execution: the gate never ran, so it carries no verdict.
pub(crate) fn unreachable_error(placement: &str, probes: &[GateEgressProbe]) -> Error {
    let unreachable = probes
        .iter()
        .filter(|probe| !probe.reachable)
        .map(|probe| match &probe.error {
            Some(error) => format!("{} ({error})", probe.endpoint),
            None => probe.endpoint.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let subject = if placement == "local" {
        "the controller".to_string()
    } else {
        format!("Lab runner `{placement}`")
    };
    let problem = format!("{subject} cannot reach declared gate egress {unreachable}");
    let mut error = Error::new(
        homeboy_core::ErrorCode::RunnerEnvironmentMismatch,
        problem.clone(),
        json!({
            "field": "gate_egress",
            "problem": problem,
            "stage": EGRESS_ADMISSION_STAGE,
            "gate_disposition": "unavailable",
            "placement": placement,
            "egress": probes,
        }),
    );
    error.retryable = Some(false);
    error
}

/// Whether `error` is an egress refusal from [`unreachable_error`].
pub(crate) fn is_unreachable(error: &Error) -> bool {
    error
        .details
        .get("stage")
        .and_then(serde_json::Value::as_str)
        == Some(EGRESS_ADMISSION_STAGE)
}

/// The probes an egress refusal recorded.
pub(crate) fn recorded_probes(details: &serde_json::Value) -> Vec<GateEgressProbe> {
    details
        .get("egress")
        .cloned()
        .and_then(|probes| serde_json::from_value(probes).ok())
        .unwrap_or_default()
}

/// Where a gate with declared egress runs.
pub(super) enum EgressAdmission {
    /// Run on `runner_id` (empty for the controller). `probes` are the
    /// reachability evidence the gate report records.
    Proceed {
        runner_id: String,
        probes: Vec<GateEgressProbe>,
    },
    /// No eligible placement can reach a declared endpoint.
    Unavailable(Error),
}

/// Choose the gate's placement for its declared egress before any gate job is
/// dispatched. A Lab placement that cannot reach an endpoint is replaced by
/// the controller only when the policy authorizes local fallback.
pub(super) fn admit(
    cwd: &Path,
    runner_id: &str,
    policy: &AgentTaskGateEnvironmentPolicy,
    timeout: Duration,
) -> EgressAdmission {
    let endpoints = &policy.egress.endpoints;
    if endpoints.is_empty() {
        return EgressAdmission::Proceed {
            runner_id: runner_id.to_string(),
            probes: Vec::new(),
        };
    }
    if runner_id.is_empty() {
        return match require_reachable(endpoints, "local") {
            Ok(probes) => EgressAdmission::Proceed {
                runner_id: String::new(),
                probes,
            },
            Err(error) => EgressAdmission::Unavailable(error),
        };
    }
    let lab = match placement::probe_egress(cwd, runner_id, policy, timeout) {
        Ok(probes) => {
            return EgressAdmission::Proceed {
                runner_id: runner_id.to_string(),
                probes,
            }
        }
        Err(error) => error,
    };
    if !is_unreachable(&lab) || !policy.egress.local_fallback {
        return EgressAdmission::Unavailable(lab);
    }
    let mut probes = recorded_probes(&lab.details);
    let local = probe(endpoints, "local");
    let local_reachable = local.iter().all(|probe| probe.reachable);
    probes.extend(local);
    if local_reachable {
        EgressAdmission::Proceed {
            runner_id: String::new(),
            probes,
        }
    } else {
        let mut error = unreachable_error(runner_id, &probes);
        error.message = format!("{} and the controller cannot either", error.message);
        error.details["problem"] = json!(error.message);
        EgressAdmission::Unavailable(error)
    }
}

#[cfg(test)]
mod tests {
    use super::placement::{
        active_transport, execute_with_context, register_lab_gate_transport, LabGateReceipt,
        LabGateRequest, LabGateTransport,
    };
    use super::*;
    use std::net::TcpListener;
    use std::sync::Mutex;

    const RUNNER: &str = "egress-blocked-runner";

    /// A runner whose egress policy blocks the declared endpoint: its
    /// readiness job probes for real while the endpoint is closed, and the
    /// endpoint opens (for the controller) only after the runner probed.
    struct EgressBlockedRunner {
        previous: Arc<dyn LabGateTransport>,
        port: u16,
        opened: Arc<Mutex<Option<TcpListener>>>,
        readiness_jobs: Arc<Mutex<usize>>,
        gate_jobs: Arc<Mutex<usize>>,
    }

    impl LabGateTransport for EgressBlockedRunner {
        fn execute(
            &self,
            cwd: &Path,
            request: &LabGateRequest,
            supervision: Option<&GateSupervision>,
        ) -> Result<LabGateReceipt> {
            if request.runner_id != RUNNER {
                return self.previous.execute(cwd, request, supervision);
            }
            if !request.preflight_only {
                *self.gate_jobs.lock().unwrap() += 1;
                panic!("a gate job was dispatched to a runner that cannot reach its egress");
            }
            *self.readiness_jobs.lock().unwrap() += 1;
            let context =
                homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
                    Some("controller-run"),
                    RUNNER,
                    "job",
                    "homeboy",
                    "reservation",
                )
                .unwrap();
            let receipt = execute_with_context(request.clone(), cwd, &context);
            let mut opened = self.opened.lock().unwrap();
            if opened.is_none() {
                *opened = Some(TcpListener::bind(("127.0.0.1", self.port)).unwrap());
            }
            receipt
        }
    }

    fn repository(root: &Path) {
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.name", "Fixture"],
            vec!["config", "user.email", "fixture@example.invalid"],
        ] {
            homeboy_test_support::git::run(root, &args);
        }
        fs::write(root.join("candidate.txt"), "candidate\n").unwrap();
        homeboy_test_support::git::run(root, &["add", "."]);
        homeboy_test_support::git::run(root, &["commit", "-qm", "candidate"]);
    }

    /// #20365: a runner that cannot reach a declared endpoint is never handed
    /// the gate. Under a placement that authorizes local fallback the gate
    /// runs on the controller; otherwise it ends unavailable before
    /// execution. Both record the endpoint in the gate evidence.
    #[test]
    #[cfg(unix)]
    fn unreachable_runner_egress_reroutes_locally_or_ends_unavailable() {
        for local_fallback in [true, false] {
            homeboy_core::test_support::with_isolated_home(|_| {
                let port = TcpListener::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap()
                    .port();
                let opened = Arc::new(Mutex::new(None));
                let readiness_jobs = Arc::new(Mutex::new(0));
                let gate_jobs = Arc::new(Mutex::new(0));
                register_lab_gate_transport(Arc::new(EgressBlockedRunner {
                    previous: active_transport(),
                    port,
                    opened: opened.clone(),
                    readiness_jobs: readiness_jobs.clone(),
                    gate_jobs: gate_jobs.clone(),
                }));
                let root = tempfile::tempdir().unwrap();
                repository(root.path());
                let endpoint = GateEgressEndpoint {
                    host: "127.0.0.1".to_string(),
                    port,
                };
                let policy = AgentTaskGateEnvironmentPolicy {
                    lab_runner: Some(RUNNER.to_string()),
                    hydrate_rust_cache: false,
                    hydrate_dependencies: false,
                    egress: GateEgressPolicy {
                        endpoints: vec![endpoint.clone()],
                        local_fallback,
                    },
                    ..Default::default()
                };
                let report = run_gate_command_with_supervision(
                    root.path(),
                    1,
                    "test -f candidate.txt",
                    AgentTaskGateVisibility::Visible,
                    AgentTaskGateRevealPolicy::FullEvidence,
                    None,
                    None,
                    &policy,
                    &[],
                )
                .unwrap();

                assert_eq!(*readiness_jobs.lock().unwrap(), 1);
                assert_eq!(*gate_jobs.lock().unwrap(), 0);
                let runner_probe = report
                    .environment
                    .egress
                    .iter()
                    .find(|probe| probe.placement == RUNNER)
                    .expect("runner probe recorded in gate evidence");
                assert_eq!(runner_probe.endpoint, endpoint);
                assert!(!runner_probe.reachable);
                if local_fallback {
                    assert_eq!(report.status, AgentTaskGateStatus::Succeeded);
                    assert_eq!(report.environment.lab_runner, None);
                    assert!(report
                        .environment
                        .egress
                        .iter()
                        .any(|probe| probe.placement == "local" && probe.reachable));
                } else {
                    assert_eq!(report.status, AgentTaskGateStatus::Unavailable);
                    assert!(report.failure_evidence.is_none());
                    assert!(report.lab_egress_unreachable());
                    let cause = report.non_execution_cause().unwrap();
                    assert!(cause.contains(RUNNER), "{cause}");
                    assert!(cause.contains(&endpoint.to_string()), "{cause}");
                }
            });
        }
    }

    #[test]
    fn endpoint_parses_host_port_and_defaults_to_443() {
        let parse = |value: &str| value.parse::<GateEgressEndpoint>();
        assert_eq!(
            parse("Playground.WordPress.net").unwrap().to_string(),
            "playground.wordpress.net:443"
        );
        assert_eq!(parse("example.com:8080").unwrap().port, 8080);
        assert_eq!(parse("[::1]:22").unwrap().to_string(), "[::1]:22");
        assert_eq!(parse("[::1]").unwrap().port, 443);
        assert!(parse("").is_err());
        assert!(parse("host:0").is_err());
        assert!(parse("host;rm -rf /").is_err());
        assert!(parse("host:http").is_err());
    }
}
