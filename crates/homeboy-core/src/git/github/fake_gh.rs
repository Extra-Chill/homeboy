//! Test-only fake-`gh` fixture shared by the REST mutation argv tests in
//! [`super::pulls`] and [`super::issues`].
//!
//! Registers a component whose `remote_url` points at `github.com/example/<id>`
//! and installs a caller-supplied `gh` shell script. The script is expected to
//! append `"$*"` to `$HOMEBOY_FAKE_GH_LOG` so tests can assert the exact argv
//! each mutation produced.
//!
//! The fixture never touches the process-wide environment: parallel tests that
//! set or restore `PATH` would otherwise race it and run the real `gh`. Instead
//! the fixture is registered for the current test thread, and
//! [`route_client`] (called from component GitHub resolution) points that
//! thread's resolved [`GhClient`] at the fixture's bin dir and log.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use super::super::gh_client::GhClient;

struct FakeGhRoute {
    bin: PathBuf,
    log: PathBuf,
}

thread_local! {
    static ACTIVE_ROUTE: RefCell<Option<FakeGhRoute>> = const { RefCell::new(None) };
}

pub(super) struct FakeGhFixture {
    pub(super) log: PathBuf,
}

pub(super) fn fake_gh_component(home: &Path, id: &str, gh_script: &str) -> FakeGhFixture {
    let source = home.join(format!("{id}-checkout"));
    std::fs::create_dir_all(&source).expect("component checkout directory");
    let registrations = home.join(".config/homeboy/components");
    std::fs::create_dir_all(&registrations).expect("component registrations directory");
    std::fs::write(
        registrations.join(format!("{id}.json")),
        serde_json::json!({
            "local_path": source,
            "remote_url": format!("https://github.com/example/{id}.git"),
        })
        .to_string(),
    )
    .expect("component registration");

    let bin = home.join("fake-gh-bin");
    std::fs::create_dir_all(&bin).expect("fake gh bin directory");
    let gh = bin.join("gh");
    homeboy_test_support::write_executable(&gh, gh_script, 0o755).expect("write fake gh");

    let log = home.join("gh.log");
    ACTIVE_ROUTE.with(|route| {
        *route.borrow_mut() = Some(FakeGhRoute {
            bin,
            log: log.clone(),
        });
    });

    FakeGhFixture { log }
}

/// Point a resolved client at this thread's active fake `gh`, if any. The
/// client's `PATH` is the fixture bin dir alone, so a missing fixture can never
/// fall through to the real, possibly unauthenticated, `gh`.
pub(in crate::git) fn route_client(client: GhClient) -> GhClient {
    ACTIVE_ROUTE.with(|route| match route.borrow().as_ref() {
        Some(route) => client
            .with_test_path(&route.bin)
            .with_test_env("HOMEBOY_FAKE_GH_LOG", &route.log),
        None => client,
    })
}

impl Drop for FakeGhFixture {
    fn drop(&mut self) {
        ACTIVE_ROUTE.with(|route| route.borrow_mut().take());
    }
}

impl FakeGhFixture {
    /// The `gh api …` invocations recorded by the fake `gh`, one argv string
    /// per call, in order. Readiness probes (`--version`, `auth status`) are
    /// filtered out.
    pub(super) fn api_calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .expect("fake gh log")
            .lines()
            .filter(|line| line.starts_with("api "))
            .map(ToString::to_string)
            .collect()
    }
}
