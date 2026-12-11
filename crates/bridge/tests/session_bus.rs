//! §7.1 automated harness skeleton: fake extension → real bridge →
//! real daemon over a private session bus.
//!
//! STAGE 2 SCOPE: this asserts step 1 only (bridge spawns, reverse-
//! registers, `GetBridgeStatus` = true, then exits 0 on stdin EOF).
//! Steps 2–5 (focus/blocked round-trip, unfocus, restart+reseed,
//! disconnect synthesis) are the Stage 3 full pass — see spec §7.1.
//! Do not read this file as claiming those steps.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// A spawned child killed on drop (bus daemons, test daemon, bridge).
struct ChildGuard(Child);

impl ChildGuard {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.0.try_wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Spawn a throwaway `dbus-daemon` session bus; returns its address.
fn spawn_private_bus() -> (String, ChildGuard) {
    let mut child = Command::new("dbus-daemon")
        .args(["--session", "--print-address=1", "--nofork"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn dbus-daemon (install dbus to run this harness)");
    let mut stdout = BufReader::new(child.stdout.take().expect("bus stdout"));
    let mut address = String::new();
    stdout
        .read_line(&mut address)
        .expect("read private bus address");
    let address = address.trim().to_owned();
    assert!(!address.is_empty(), "dbus-daemon printed no address");
    (address, ChildGuard(child))
}

/// Daemon binary from `CARGO_TARGET_DIR`, else `<ws>/target/debug`.
fn daemon_binary() -> PathBuf {
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug"));
    let path = target_dir.join("wellbeing-daemon");
    assert!(
        path.is_file(),
        "wellbeing-daemon binary not found at {} — build it first: \
         cargo build -p wellbeing-daemon -p wellbeing-bridge",
        path.display()
    );
    path
}

#[zbus::proxy(
    interface = "org.wellbeing.v1.Controller",
    default_service = "org.wellbeing.v1.Controller",
    default_path = "/org/wellbeing/Controller"
)]
trait DaemonController {
    async fn get_bridge_status(&self) -> zbus::Result<bool>;
}

async fn connect_at(address: &str) -> zbus::Connection {
    zbus::connection::Builder::address(address)
        .expect("address builder")
        .build()
        .await
        .expect("connect to private session bus")
}

async fn wait_for_name_owner(conn: &zbus::Connection, name: &str) {
    use zbus::fdo::DBusProxy;
    use zbus::names::BusName;
    let proxy = DBusProxy::new(conn).await.expect("DBus proxy");
    let name = BusName::try_from(name).expect("daemon bus name");
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        if proxy.name_has_owner(name.clone()).await.unwrap_or(false) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not own its name within {WAIT_TIMEOUT:?}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn wait_for_bridge_status(client: &DaemonControllerProxy<'_>) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match client.get_bridge_status().await {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => panic!("GetBridgeStatus call failed: {e}"),
        }
        assert!(
            Instant::now() < deadline,
            "bridge did not register within {WAIT_TIMEOUT:?}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn wait_for_exit(child: &mut ChildGuard) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match child.try_wait().expect("poll bridge exit") {
            Some(status) => {
                assert!(status.success(), "bridge exited unsuccessfully: {status}");
                return;
            }
            None => assert!(
                Instant::now() < deadline,
                "bridge did not exit within {WAIT_TIMEOUT:?} of stdin EOF"
            ),
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Step 1 (S2 scope): the real bridge binary spawns against a
/// private session bus (system bus isolated to an empty throwaway
/// bus so the system-first resolution falls through to session),
/// reverse-registers with the real daemon, and exits 0 on stdin EOF.
#[tokio::test]
async fn bridge_registers_then_exits_on_stdin_eof() {
    let (session_address, _session_bus) = spawn_private_bus();
    let (system_address, _system_bus) = spawn_private_bus();
    let data_home = tempfile::TempDir::new().expect("temp XDG_DATA_HOME");

    let mut daemon = ChildGuard(
        Command::new(daemon_binary())
            .env("DBUS_SESSION_BUS_ADDRESS", &session_address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &system_address)
            .env("XDG_DATA_HOME", data_home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn wellbeing-daemon"),
    );

    let client_conn = connect_at(&session_address).await;
    wait_for_name_owner(&client_conn, "org.wellbeing.v1.Controller").await;
    let client = DaemonControllerProxy::builder(&client_conn)
        .build()
        .await
        .expect("controller proxy");

    // Fake extension = the bridge's pipes, held open without frames
    // (step-1 "just pipes" per §7.1; framed traffic is Stage 3).
    let mut bridge = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_wellbeing-bridge"))
            .env("DBUS_SESSION_BUS_ADDRESS", &session_address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &system_address)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn wellbeing-bridge"),
    );
    let bridge_stdin = bridge.0.stdin.take().expect("bridge stdin");

    wait_for_bridge_status(&client).await;

    drop(bridge_stdin);
    wait_for_exit(&mut bridge).await;

    let _ = daemon.try_wait();
}
