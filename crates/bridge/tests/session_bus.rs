//! §7.1 automated harness: fake extension → real bridge → real daemon
//! over a private session bus (system bus isolated to a throwaway bus).
//!
//! Full pass, in order:
//! 1. Register: bridge spawns, fake-ext connects (just pipes), bridge
//!    reverse-registers ⇒ `GetBridgeStatus` = true.
//! 2. Focus: seed a Block policy for example.com via D-Bus
//!    `CreatePolicy` BEFORE focus, then fake-ext sends focus ⇒ pinned
//!    `domain_blocked` stdout frame. The reason byte is pinned from
//!    `BlockReason::DomainBlock = 4`
//!    (`crates/core/src/domain/window_types.rs:20`), which the daemon
//!    emits for a Block-effect domain policy
//!    (`crates/daemon/src/blocking/core/mod.rs:1329-1335`); the bridge
//!    forwards it verbatim (`crates/bridge/src/extension_msg.rs`).
//! 3. Unfocus ⇒ `GetBlockedDomains` no longer contains the host.
//! 4. Restart + signal reseed: SIGKILL the bridge, spawn a fresh one,
//!    fake-ext re-reports focus ⇒ status true + the same pinned frame
//!    re-emitted **via the `DomainEvent` signal path** explicitly —
//!    this is NOT a probe assertion (the 60s minute-tick probe cannot
//!    fire inside the 5s bounded waits; probe coverage lives in the
//!    daemon's private-bus `tick_probe_live_*` tests, spec §2.7).
//! 5. Disconnect synthesis: close fake-ext stdin ⇒ bridge exits ≤5s ⇒
//!    daemon synthesizes Unfocus ⇒ `GetBridgeStatus` = false and the
//!    blocked entry is cleared.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use wellbeing_core::{
    AppClass, BlockedDomainEntry, DomainPattern, Effect, PolicyId, PolicyInput, TargetType,
};

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const BLOCKED_HOST: &str = "example.com";
const FOCUS_FRAME: &str = r#"{"type":"focus","domain":"example.com","tabId":7,"windowId":1}"#;
const UNFOCUS_FRAME: &str = r#"{"type":"unfocus","tabId":7,"windowId":1}"#;
/// Pinned oracle for steps 2 and 4; zero alternates (spec §7.1).
const PINNED_BLOCKED_FRAME: &str =
    r#"{"type":"domain_blocked","domain":"example.com","blocked":true,"reason":4}"#;
/// Pinned oracle for the registration status frame (steps 1 and 4).
const PINNED_DAEMON_STATUS_FRAME: &str = r#"{"type":"daemon_status","connected":true}"#;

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

/// Read framed native-messaging messages off the bridge stdout pipe on
/// a blocking thread so the async test can poll them with timeouts.
fn spawn_frame_reader(stdout: ChildStdout) -> Receiver<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = stdout;
        loop {
            let mut header = [0u8; 4];
            if reader.read_exact(&mut header).is_err() {
                break;
            }
            let len = u32::from_le_bytes(header) as usize;
            if len > 1_048_576 {
                break;
            }
            let mut payload = vec![0u8; len];
            if reader.read_exact(&mut payload).is_err() {
                break;
            }
            let Ok(text) = String::from_utf8(payload) else {
                break;
            };
            if tx.send(text).is_err() {
                break;
            }
        }
    });
    rx
}

/// The fake extension: the real bridge process plus its framed pipes.
struct FakeBridge {
    child: ChildGuard,
    stdin: Option<ChildStdin>,
    frames: Receiver<String>,
}

fn spawn_fake_bridge(session_address: &str, system_address: &str) -> FakeBridge {
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_wellbeing-bridge"))
            .arg("serve")
            .env("DBUS_SESSION_BUS_ADDRESS", session_address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", system_address)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn wellbeing-bridge"),
    );
    let stdin = child.0.stdin.take().expect("bridge stdin");
    let stdout = child.0.stdout.take().expect("bridge stdout");
    FakeBridge {
        child,
        stdin: Some(stdin),
        frames: spawn_frame_reader(stdout),
    }
}

impl FakeBridge {
    fn send_json(&mut self, text: &str) {
        let stdin = self.stdin.as_mut().expect("bridge stdin still open");
        let len = u32::try_from(text.len()).expect("frame length fits u32");
        stdin
            .write_all(&len.to_le_bytes())
            .expect("write frame header");
        stdin.write_all(text.as_bytes()).expect("write frame body");
        stdin.flush().expect("flush frame");
    }

    fn sigkill(&mut self) {
        self.child.0.kill().expect("SIGKILL bridge");
    }
}

#[zbus::proxy(
    interface = "org.wellbeing.v1.Controller",
    default_service = "org.wellbeing.v1.Controller",
    default_path = "/org/wellbeing/Controller"
)]
trait DaemonController {
    async fn get_bridge_status(&self) -> zbus::Result<bool>;
    async fn get_blocked_domains(&self) -> zbus::Result<Vec<BlockedDomainEntry>>;
    async fn create_policy(&self, input: PolicyInput) -> zbus::Result<PolicyId>;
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

async fn wait_for_bridge_status(client: &DaemonControllerProxy<'_>, expected: bool, step: &str) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match client.get_bridge_status().await {
            Ok(actual) if actual == expected => return,
            Ok(_) => {}
            Err(e) => panic!("{step}: GetBridgeStatus call failed: {e}"),
        }
        assert!(
            Instant::now() < deadline,
            "{step}: GetBridgeStatus did not become {expected} within {WAIT_TIMEOUT:?}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Bounded settle after first status-true: the daemon registry write
/// precedes the RegisterBridge reply the bridge uses to open its emit
/// gate, and the daemon's DomainEvent forwarder installs its match
/// rule around the same moment. Two further true polls a poll-interval
/// apart put the harness on the direct-emit path instead of relying
/// on the bridge resync re-emit racing match installation. Residual
/// risk: the polls shrink but do not eliminate that race — on a slow
/// machine the harness can false-fail and may need a rerun; in the
/// product the same loss is backstopped by the ≤60s tick probe, so
/// it delays rather than drops the seed.
async fn wait_for_bridge_status_settled(client: &DaemonControllerProxy<'_>, step: &str) {
    wait_for_bridge_status(client, true, step).await;
    for _ in 0..2 {
        tokio::time::sleep(POLL_INTERVAL).await;
        match client.get_bridge_status().await {
            Ok(true) => {}
            Ok(false) => panic!("{step}: bridge lost registration during settle polls"),
            Err(e) => panic!("{step}: GetBridgeStatus during settle failed: {e}"),
        }
    }
}

async fn wait_for_blocked_presence(client: &DaemonControllerProxy<'_>, present: bool, step: &str) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match client.get_blocked_domains().await {
            Ok(entries) => {
                let found = entries.iter().any(|e| e.domain.as_str() == BLOCKED_HOST);
                if found == present {
                    return;
                }
            }
            Err(e) => panic!("{step}: GetBlockedDomains call failed: {e}"),
        }
        assert!(
            Instant::now() < deadline,
            "{step}: blocked entry for {BLOCKED_HOST} did not reach present={present} \
             within {WAIT_TIMEOUT:?}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn wait_for_daemon_status_frame(frames: &Receiver<String>, step: &str) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match frames.recv_timeout(POLL_INTERVAL) {
            Ok(text) => {
                assert_eq!(
                    text, PINNED_DAEMON_STATUS_FRAME,
                    "{step}: expected pinned daemon_status frame, got {text}"
                );
                return;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => assert!(
                Instant::now() < deadline,
                "{step}: no daemon_status frame within {WAIT_TIMEOUT:?}"
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("{step}: bridge stdout closed before the daemon_status frame arrived")
            }
        }
    }
}

const PINNED_SYNC_FRAME: &str =
    r#"{"type":"blocked_domains_sync","domains":[{"domain":"example.com","reason":4}]}"#;
const SYNC_REQUEST_FRAME: &str = r#"{"type":"sync_request"}"#;

fn wait_for_pinned_frame(frames: &Receiver<String>, step: &str) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match frames.recv_timeout(POLL_INTERVAL) {
            Ok(text) => {
                // Handshake/on-demand snapshots interleave with the
                // per-domain frames; they are not the pinned oracle.
                if text.starts_with(r#"{"type":"blocked_domains_sync""#) {
                    assert!(
                        Instant::now() < deadline,
                        "{step}: no domain_blocked frame within {WAIT_TIMEOUT:?}"
                    );
                    continue;
                }
                assert_eq!(
                    text, PINNED_BLOCKED_FRAME,
                    "{step}: expected pinned domain_blocked frame, got {text}"
                );
                return;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => assert!(
                Instant::now() < deadline,
                "{step}: no domain_blocked frame within {WAIT_TIMEOUT:?}"
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("{step}: bridge stdout closed before the pinned frame arrived")
            }
        }
    }
}

fn wait_for_sync_frame(frames: &Receiver<String>, step: &str) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match frames.recv_timeout(POLL_INTERVAL) {
            Ok(text) if text == PINNED_SYNC_FRAME => return,
            Ok(_) => assert!(
                Instant::now() < deadline,
                "{step}: no blocked_domains_sync frame within {WAIT_TIMEOUT:?}"
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => assert!(
                Instant::now() < deadline,
                "{step}: no blocked_domains_sync frame within {WAIT_TIMEOUT:?}"
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("{step}: bridge stdout closed before the sync frame arrived")
            }
        }
    }
}

async fn wait_for_termination(child: &mut ChildGuard, expect_success: bool, step: &str) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match child.try_wait().expect("poll bridge exit") {
            Some(status) => {
                if expect_success {
                    assert!(
                        status.success(),
                        "{step}: bridge exited unsuccessfully: {status}"
                    );
                }
                return;
            }
            None => assert!(
                Instant::now() < deadline,
                "{step}: bridge did not terminate within {WAIT_TIMEOUT:?}"
            ),
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn block_policy_for_example() -> PolicyInput {
    PolicyInput {
        name: "session-bus-example-block".to_owned(),
        effect: Effect::Block,
        target_type: TargetType::Domain,
        app_class: AppClass::new("unknown").expect("valid placeholder app class"),
        category_name: String::new(),
        domain_pattern: DomainPattern::new(BLOCKED_HOST).expect("valid domain pattern"),
        priority: 100,
        time_limit_minutes: 0,
        schedule_json: "[]".to_owned(),
    }
}

/// Full §7.1 flow: register → focus/blocked → unfocus → restart+reseed
/// → disconnect synthesis, fake extension → real bridge → test daemon.
#[tokio::test]
async fn session_bus_full_domain_blocked_flow() {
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

    // Step 1: register. The fake extension is just the bridge's pipes;
    // the bridge reverse-registers with the daemon.
    let mut fake = spawn_fake_bridge(&session_address, &system_address);
    wait_for_bridge_status_settled(&client, "step 1 register").await;
    wait_for_daemon_status_frame(&fake.frames, "step 1 register");
    eprintln!("step 1 register: GetBridgeStatus=true, pinned daemon_status frame received");

    // Seed the Block policy BEFORE focus (spec §7.1 step 2).
    client
        .create_policy(block_policy_for_example())
        .await
        .expect("step 2: CreatePolicy Block example.com");

    // Step 2: focus ⇒ pinned domain_blocked frame on bridge stdout.
    fake.send_json(FOCUS_FRAME);
    wait_for_pinned_frame(&fake.frames, "step 2 focus");
    wait_for_blocked_presence(&client, true, "step 2 focus").await;
    eprintln!("step 2 focus: pinned domain_blocked frame received, blocked entry present");

    // Step 2b: on-demand sync_request ⇒ fresh snapshot frame.
    fake.send_json(SYNC_REQUEST_FRAME);
    wait_for_sync_frame(&fake.frames, "step 2b sync_request");
    eprintln!("step 2b sync_request: pinned blocked_domains_sync frame received");

    // Step 3: unfocus ⇒ blocked entry cleared (deterministic assert).
    fake.send_json(UNFOCUS_FRAME);
    wait_for_blocked_presence(&client, false, "step 3 unfocus").await;
    eprintln!("step 3 unfocus: GetBlockedDomains no longer contains {BLOCKED_HOST}");

    // Step 4: SIGKILL, fresh bridge, re-report focus. The re-emitted
    // frame arrives via the DomainEvent signal path
    // (handle_domain_focus); NOT a probe assertion — the 60s tick
    // probe cannot fire within these 5s bounded waits.
    fake.sigkill();
    wait_for_termination(&mut fake.child, false, "step 4 sigkill").await;
    drop(fake);
    let mut fake = spawn_fake_bridge(&session_address, &system_address);
    wait_for_bridge_status_settled(&client, "step 4 restart register").await;
    wait_for_daemon_status_frame(&fake.frames, "step 4 restart register");
    fake.send_json(FOCUS_FRAME);
    wait_for_pinned_frame(&fake.frames, "step 4 signal reseed");
    wait_for_blocked_presence(&client, true, "step 4 signal reseed").await;
    eprintln!("step 4 restart+signal-reseed: status true, pinned frame re-emitted via signal path");

    // Step 5: close stdin ⇒ bridge exits ≤5s ⇒ daemon owner-watch
    // synthesis (bridge unique name disappears, controller.rs)
    // clears the blocked entry and unregisters the bridge.
    drop(fake.stdin.take().expect("bridge stdin still open"));
    wait_for_termination(&mut fake.child, true, "step 5 stdin EOF").await;
    wait_for_bridge_status(&client, false, "step 5 disconnect synthesis").await;
    wait_for_blocked_presence(&client, false, "step 5 disconnect synthesis").await;
    eprintln!("step 5 disconnect: bridge exited, GetBridgeStatus=false, blocked entry cleared");

    let _ = daemon.try_wait();
    let _ = fake.child.try_wait();
}
