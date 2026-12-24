//! Shared fixtures for lab-runner tests.

use crate::{
    Runner, RunnerKind, RunnerPolicy, RunnerSession, RunnerSessionRole, RunnerSettings,
    RunnerTunnelMode,
};
use chrono::Utc;

/// Re-execute an environment-mutating test alone. Module-local locks cannot
/// protect unrelated readers of PATH (or source-sync policy) in libtest workers.
/// Call before acquiring any environment lock or creating an isolated HOME.
/// Returns true in the parent, where the caller must return immediately.
pub(crate) fn isolated_process() -> bool {
    const CHILD: &str = "HOMEBOY_LAB_ISOLATED_TEST";
    let name = std::thread::current()
        .name()
        .expect("named libtest thread")
        .to_owned();
    // Nextest already runs each named test in its own process. Avoid a
    // redundant re-exec there and let nextest capture the test's own failure.
    let nextest_isolated = std::env::var("NEXTEST_EXECUTION_MODE").as_deref()
        == Ok("process-per-test")
        && std::env::var("NEXTEST_TEST_NAME").as_deref() == Ok(name.as_str());
    if nextest_isolated || std::env::var(CHILD).as_deref() == Ok(name.as_str()) {
        return false;
    }
    let mut command = std::process::Command::new(std::env::current_exe().expect("test executable"));
    command
        .args(["--exact", &name, "--nocapture"])
        .env(CHILD, &name);
    let output = homeboy_core::test_support::bounded_output(command);
    assert!(
        output.status.success(),
        "isolated test {name} failed ({}):\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

/// HOME/XDG and core's root/cache overrides are process-global. Run legacy
/// ambient-root fixtures in their own libtest process; root-injected tests can
/// continue in parallel without observing a temporary home being removed.
pub(crate) fn with_isolated_home(body: impl FnOnce(&tempfile::TempDir)) {
    if !isolated_process() {
        homeboy_core::test_support::with_isolated_home(body);
    }
}

pub(crate) fn ssh_runner() -> Runner {
    Runner {
        id: "lab".to_string(),
        kind: RunnerKind::Ssh,
        server_id: Some("srv".to_string()),
        workspace_root: Some("/srv/homeboy".to_string()),
        settings: RunnerSettings {
            daemon: true,
            ..Default::default()
        },
        env: Default::default(),
        secret_env: Default::default(),
        resources: Default::default(),
        policy: RunnerPolicy::default(),
    }
}

pub(crate) fn direct_ssh_session(lease_id: &str) -> RunnerSession {
    RunnerSession {
        runner_id: "homeboy-lab".to_string(),
        mode: RunnerTunnelMode::DirectSsh,
        role: RunnerSessionRole::Controller,
        server_id: Some("homeboy-lab".to_string()),
        controller_id: None,
        broker_url: None,
        remote_daemon_address: Some("127.0.0.1:49152".to_string()),
        local_port: Some(49153),
        local_url: Some("http://127.0.0.1:49153".to_string()),
        tunnel_pid: Some(1234),
        tunnel_process_start_identity: None,
        proxy_forward: None,
        remote_daemon_pid: Some(4242),
        remote_daemon_lease_id: Some(lease_id.to_string()),
        homeboy_version: "test".to_string(),
        homeboy_build_identity: Some("homeboy test+abc123".to_string()),
        machine_id: None,
        connected_at: Utc::now().to_rfc3339(),
        worker_identity: None,
        worker_pid: None,
        last_seen_at: None,
    }
}

/// The loopback endpoint of a stopped daemon: connections are refused at once,
/// and no other process can answer there while this value is alive.
///
/// Releasing a port and expecting it to stay dead is a race: the kernel can
/// hand it to another test's fake daemon. This socket stays bound without ever
/// listening, and without the `SO_REUSEADDR` that std's `TcpListener::bind`
/// sets, which would let another listener share the port.
pub(crate) struct RefusedEndpoint(std::net::TcpListener);

impl RefusedEndpoint {
    pub(crate) fn reserve() -> Self {
        use std::os::fd::FromRawFd;

        // SAFETY: `sockaddr_in` is plain data, valid when zeroed; port 0 asks
        // the kernel for a free port.
        let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        address.sin_family = libc::AF_INET as libc::sa_family_t;
        address.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
        // SAFETY: the descriptor is checked and then owned only by the
        // returned value; `address` outlives the call that reads it.
        unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
            let socket = std::net::TcpListener::from_raw_fd(fd);
            let bound = libc::bind(
                fd,
                std::ptr::addr_of!(address).cast(),
                std::mem::size_of_val(&address) as libc::socklen_t,
            );
            assert_eq!(bound, 0, "bind: {}", std::io::Error::last_os_error());
            Self(socket)
        }
    }

    pub(crate) fn address(&self) -> std::net::SocketAddr {
        self.0.local_addr().expect("refused endpoint address")
    }

    pub(crate) fn url(&self) -> String {
        format!("http://{}", self.address())
    }
}

#[test]
fn refused_endpoint_cannot_be_answered_by_another_listener() {
    let endpoint = RefusedEndpoint::reserve();

    let taken = std::net::TcpListener::bind(endpoint.address()).expect_err("port is reserved");
    assert_eq!(taken.kind(), std::io::ErrorKind::AddrInUse);
    let refused = std::net::TcpStream::connect(endpoint.address()).expect_err("nothing listens");
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
}

/// Heap bytes the current thread holds, counted by [`ThreadHeap`]. Each thread
/// counts only what it allocates and frees, so parallel tests do not disturb
/// each other's measurement.
pub(crate) fn thread_heap_bytes() -> isize {
    THREAD_HEAP_BYTES.with(std::cell::Cell::get)
}

thread_local! {
    static THREAD_HEAP_BYTES: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

/// The test binary's allocator: the system allocator, plus a per-thread count
/// of live heap bytes for retained-memory assertions.
pub(crate) struct ThreadHeap;

impl ThreadHeap {
    fn count(delta: isize) {
        let _ = THREAD_HEAP_BYTES.try_with(|bytes| bytes.set(bytes.get() + delta));
    }
}

// SAFETY: every call delegates to the system allocator unchanged; the counter
// is a const-initialized thread-local `Cell`, which never allocates.
unsafe impl std::alloc::GlobalAlloc for ThreadHeap {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        Self::count(layout.size() as isize);
        std::alloc::System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        Self::count(-(layout.size() as isize));
        std::alloc::System.dealloc(ptr, layout)
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        Self::count(layout.size() as isize);
        std::alloc::System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        Self::count(new_size as isize - layout.size() as isize);
        std::alloc::System.realloc(ptr, layout, new_size)
    }
}
