//! `connect` and `disconnect` against a localhost SSH runner whose daemon runs
//! as the host unit. A fake `homeboy` answers for the daemon a state file names,
//! a fake `systemctl` starts the unit, and a loopback server plays its endpoint.

use super::super::{connect, disconnect, read_session};
use super::service_unit_name;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

const RUNNER: &str = "local-runner";
const IDENTITY: &str = "homeboy 0.284.0+test";

const FAKE_HOMEBOY: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> '__HOME__/homeboy.log'
daemon=$(cat '__HOME__/daemon')
status() {
  printf '{"success":true,"data":{"running":true,"reachable":true,"fresh":true,"freshness":{"active_jobs":%s},"state":{"address":"__ADDRESS__","pid":%s,"lease_id":"%s","service_manager":%s,"active_version":"0.284.0","active_build":"homeboy 0.284.0+test"}}}\n' "$1" "$2" "$3" "$4"
}
case "$1 $2" in
  "self identity")
    printf '%s\n' '{"success":true,"data":{"machine_id":"machine-connect-test","version":"0.284.0","display":"homeboy 0.284.0+test"}}' ;;
  "daemon status")
    case "$daemon" in
      none) printf '%s\n' '{"success":true,"data":{"running":false,"reachable":false,"fresh":false}}' ;;
      direct-idle) status 0 41 lease-direct null ;;
      direct-busy) status 2 41 lease-direct null ;;
      unit) status 0 42 lease-unit '"systemd"' ;;
    esac ;;
  "daemon stop")
    [ "$3 $4" = "--lease-id lease-direct" ] || exit 2
    printf none > '__HOME__/daemon'
    printf '%s\n' '{"success":true,"data":{"action":"stop","stopped":true}}' ;;
  *) exit 64 ;;
esac
"#;

/// A unit started beside a live daemon would fail to take the state directory,
/// so the start only succeeds once no other daemon holds it.
const FAKE_SYSTEMCTL: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> '__HOME__/systemctl.log'
[ ! -e '__HOME__/no-systemd' ] || exit 1
case "$*" in
  "--user start homeboy-runner.service"|"--user enable --now homeboy-runner.service")
    case $(cat '__HOME__/daemon') in
      none|unit) printf unit > '__HOME__/daemon' ;;
      *) exit 1 ;;
    esac ;;
esac
"#;

struct Host {
    home: PathBuf,
    address: String,
    stop: Arc<AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
}

impl Host {
    /// `daemon` is the daemon the host already runs: `none`, `direct-idle`,
    /// `direct-busy` or `unit`.
    fn new(home: &Path, daemon: &str) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("daemon endpoint");
        listener.set_nonblocking(true).expect("non-blocking");
        let address = listener.local_addr().expect("address").to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).expect("blocking stream");
                let mut request = [0; 4096];
                let length = stream.read(&mut request).unwrap_or_default();
                let body = if request[..length].starts_with(b"GET /health ") {
                    r#"{"freshness":{"fresh":true,"restartable":true,"lease_id":"lease-unit","pid":42,"active_jobs":0},"pid":42}"#
                } else {
                    r#"{"version":"0.284.0","build_identity":{"display":"homeboy 0.284.0+test"}}"#
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let host = Self {
            home: home.to_path_buf(),
            address,
            stop,
            server: Some(server),
        };
        std::fs::write(home.join("daemon"), daemon).expect("seed daemon");
        // The runner shell puts `$HOME/.local/bin` first on PATH.
        let bin = home.join(".local/bin");
        std::fs::create_dir_all(&bin).expect("runner bin");
        for (path, script) in [
            (host.homeboy(), FAKE_HOMEBOY),
            (bin.join("systemctl"), FAKE_SYSTEMCTL),
        ] {
            let script = script
                .replace("__HOME__", home.to_str().expect("home"))
                .replace("__ADDRESS__", &host.address);
            homeboy_test_support::write_executable(&path, script, 0o755).expect("write shim");
        }
        host.add_runner(RUNNER);
        host
    }

    fn homeboy(&self) -> PathBuf {
        self.home.join("remote-homeboy")
    }

    fn add_runner(&self, id: &str) {
        homeboy_core::server::create(
            &serde_json::json!({ "id": id, "host": "localhost", "user": "test" }).to_string(),
            false,
        )
        .expect("create server");
        crate::create(
            &serde_json::json!({ "id": id, "kind": "ssh", "homeboy_path": self.homeboy() })
                .to_string(),
            false,
        )
        .expect("create runner");
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.home.join(file)).unwrap_or_default()
    }

    fn unit_installed(&self) -> bool {
        self.home
            .join(".config/systemd/user")
            .join(service_unit_name())
            .exists()
    }

    fn assert_attached_to_the_unit(&self) {
        let (report, code) = connect(RUNNER).expect("connect result");
        assert_eq!(code, 0, "{report:?}");
        assert!(report.connected);
        assert_eq!(self.read("daemon"), "unit");
        assert!(self.unit_installed());
        let session = read_session(RUNNER)
            .expect("read session")
            .expect("session");
        assert_eq!(
            session.remote_daemon_lease_id.as_deref(),
            Some("lease-unit")
        );
        assert_eq!(session.remote_daemon_pid, Some(42));
        assert_eq!(session.remote_daemon_address, Some(self.address.clone()));
        assert_eq!(session.homeboy_build_identity.as_deref(), Some(IDENTITY));
        assert_eq!(session.machine_id.as_deref(), Some("machine-connect-test"));
    }

    /// `connect` failed without stopping the host's daemon or adding a unit.
    fn assert_refused(&self, daemon: &str, reason: &str) {
        let (report, code) = connect(RUNNER).expect("connect result");
        assert_ne!(code, 0);
        assert!(!report.connected);
        let message = report.failure_message.expect("failure message");
        assert!(message.contains(reason), "{message}");
        assert_eq!(self.read("daemon"), daemon);
        assert!(!self.read("homeboy.log").contains("daemon stop"));
        assert!(!self.unit_installed());
        assert!(read_session(RUNNER).expect("read session").is_none());
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

#[test]
fn connect_installs_the_unit_on_a_host_that_has_none() {
    crate::test_support::with_isolated_home(|home| {
        let host = Host::new(home.path(), "none");
        host.assert_attached_to_the_unit();
        assert!(!host.read("homeboy.log").contains("daemon stop"));
    });
}

#[test]
fn connect_hands_an_idle_direct_daemon_over_to_the_unit() {
    crate::test_support::with_isolated_home(|home| {
        let host = Host::new(home.path(), "direct-idle");
        host.assert_attached_to_the_unit();
        assert!(host
            .read("homeboy.log")
            .contains("daemon stop --lease-id lease-direct"));
    });
}

#[test]
fn connect_refuses_a_busy_direct_daemon_with_its_job_count() {
    crate::test_support::with_isolated_home(|home| {
        let host = Host::new(home.path(), "direct-busy");
        host.assert_refused("direct-busy", "2 active job(s)");
        assert!(!host.read("systemctl.log").contains("start"));
    });
}

#[test]
fn connect_names_missing_systemd_user_services_and_keeps_the_daemon() {
    for daemon in ["none", "direct-idle"] {
        crate::test_support::with_isolated_home(|home| {
            let host = Host::new(home.path(), daemon);
            std::fs::write(home.path().join("no-systemd"), "").expect("disable systemd");
            host.assert_refused(daemon, "no systemd user services");
        });
    }
}

#[test]
fn disconnect_closes_the_session_and_leaves_the_daemon_running() {
    crate::test_support::with_isolated_home(|home| {
        let host = Host::new(home.path(), "none");
        host.assert_attached_to_the_unit();

        assert!(disconnect(RUNNER).expect("disconnect").disconnected);

        assert!(read_session(RUNNER).expect("read session").is_none());
        assert_eq!(host.read("daemon"), "unit");
        assert!(!host.read("homeboy.log").contains("daemon stop"));
        assert!(!host.read("systemctl.log").contains(" stop "));
        assert!(!disconnect(RUNNER).expect("repeat disconnect").disconnected);
        host.assert_attached_to_the_unit();
    });
}

#[test]
fn connect_records_the_machine_refuses_an_alias_and_refreshes_cached_probes() {
    crate::test_support::with_isolated_home(|home| {
        let host = Host::new(home.path(), "unit");
        crate::runner_probe_gate::invalidate_runner_probes(RUNNER);
        let probes = Arc::new(AtomicUsize::new(0));
        let probe = |answer: &'static str| -> String {
            let probes = Arc::clone(&probes);
            crate::runner_probe_gate::deduplicated_probe(
                RUNNER,
                "connect-invalidation",
                "same-runtime-probe",
                move || {
                    probes.fetch_add(1, Ordering::SeqCst);
                    Ok(answer.to_string())
                },
            )
            .expect("probe")
        };
        assert_eq!(probe("missing"), "missing");

        host.assert_attached_to_the_unit();

        assert_eq!(probe("present"), "present");
        assert_eq!(probes.load(Ordering::SeqCst), 2);

        host.add_runner("alias-runner");
        let error = connect("alias-runner").expect_err("second machine registration refused");
        assert_eq!(error.code.as_str(), "runner.machine_already_registered");
        assert!(error.message.contains(RUNNER));
        assert!(error.message.contains(&format!("runner dev-sync {RUNNER}")));
        assert!(read_session("alias-runner").expect("read alias").is_none());
        // The registration that owns the machine reconnects.
        host.assert_attached_to_the_unit();
    });
}
