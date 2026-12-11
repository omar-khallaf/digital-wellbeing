//! Shared test helpers for the blocking/enforcement feature.
//!
//! Provides [`MockPlatform`], [`setup`], and [`dt`] used by
//! persistence and core test modules. Only compiled in `#[cfg(test)]`.

#![cfg(test)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio::sync::mpsc;
use wellbeing_core::{
    AppClass, BlockedAppEntry, BlockedDomainEntry, DomainPattern, Uid, VirtualClock,
};

use crate::blocking::EnforcerActor;
use crate::dbus::BridgeRegistry;
use crate::platform::linux::{BridgeManagerProxy, ManagerProxy};
use crate::platform::{Platform, PlatformEvent, PluginRegistry};
use crate::signal::DaemonSignal;
use crate::store::{DbPool, StoreBuilder};

pub struct MockPlatform {
    registry: Arc<RwLock<PluginRegistry>>,
}

impl MockPlatform {
    pub fn new() -> Self {
        Self {
            registry: Arc::new(RwLock::new(PluginRegistry::new())),
        }
    }
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl Platform for MockPlatform {
    type EventStream = tokio_stream::wrappers::ReceiverStream<PlatformEvent>;

    fn registry(&self) -> Arc<RwLock<PluginRegistry>> {
        self.registry.clone()
    }
}

pub fn dt(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(secs, 0).unwrap()
}

/// Create an EnforcerActor with a real SQLite database and mocks.
///
/// The returned blocked-domains map handle is the same `Arc` the actor
/// writes to, so tests can assert domain block state directly.
pub async fn setup() -> (
    TempDir,
    DbPool,
    EnforcerActor<MockPlatform, VirtualClock>,
    mpsc::Receiver<DaemonSignal>,
    Arc<RwLock<HashMap<Uid, HashMap<DomainPattern, BlockedDomainEntry>>>>,
) {
    setup_with_bridge_registry(Arc::new(RwLock::new(BridgeRegistry::new()))).await
}

/// Like [`setup`], but the actor shares the caller's bridge registry,
/// so probe tests can register fake bridges the tick can reach.
pub async fn setup_with_bridge_registry(
    bridge_registry: Arc<RwLock<BridgeRegistry>>,
) -> (
    TempDir,
    DbPool,
    EnforcerActor<MockPlatform, VirtualClock>,
    mpsc::Receiver<DaemonSignal>,
    Arc<RwLock<HashMap<Uid, HashMap<DomainPattern, BlockedDomainEntry>>>>,
) {
    let tmp = TempDir::new().expect("temp dir");
    let db_path = tmp.path().join("test.db");
    let pool = StoreBuilder::new(db_path)
        .build()
        .await
        .expect("build store");
    let (signal_tx, signal_rx) = mpsc::channel(256);
    let platform = Arc::new(MockPlatform::new());
    let clock = VirtualClock::new(dt(1_000_000));
    let blocked_apps = Arc::new(RwLock::new(HashMap::<
        Uid,
        HashMap<AppClass, BlockedAppEntry>,
    >::new()));
    let blocked_domains = Arc::new(RwLock::new(HashMap::<
        Uid,
        HashMap<DomainPattern, BlockedDomainEntry>,
    >::new()));

    let (actor, _) = EnforcerActor::new(
        pool.clone(),
        platform,
        clock,
        signal_tx,
        blocked_apps,
        blocked_domains.clone(),
        bridge_registry,
    );

    (tmp, pool, actor, signal_rx, blocked_domains)
}

/// A private `dbus-daemon` session bus owned by the test; killed on
/// drop. Connections are built against its explicit address, never the
/// process-global session address.
pub struct PrivateBus {
    address: String,
    child: Child,
}

impl PrivateBus {
    pub fn address(&self) -> &str {
        &self.address
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn a private session bus, or `None` when `dbus-daemon` is not
/// available (live-bus tests skip with a message in that case).
pub fn spawn_private_bus() -> Option<PrivateBus> {
    let mut child = Command::new("dbus-daemon")
        .args(["--session", "--print-address=1", "--nofork"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = BufReader::new(child.stdout.take()?);
    let mut address = String::new();
    stdout.read_line(&mut address).ok()?;
    let address = address.trim().to_owned();
    if address.is_empty() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    Some(PrivateBus { address, child })
}

/// Build a bridge proxy on a fresh connection to the bus at `address`.
pub async fn bridge_proxy_at(address: &str) -> Option<BridgeManagerProxy<'static>> {
    let conn = zbus::connection::Builder::address(address)
        .ok()?
        .build()
        .await
        .ok()?;
    BridgeManagerProxy::builder(&conn)
        .destination("org.wellbeing.v1.Bridge")
        .ok()?
        .build()
        .await
        .ok()
}

/// Build a plugin (Manager) proxy on a fresh connection to the bus at
/// `address`, so tests can register a fake plugin in a registry.
pub async fn manager_proxy_at(address: &str) -> Option<ManagerProxy<'static>> {
    let conn = zbus::connection::Builder::address(address)
        .ok()?
        .build()
        .await
        .ok()?;
    ManagerProxy::builder(&conn)
        .destination("org.wellbeing.v1.Manager")
        .ok()?
        .build()
        .await
        .ok()
}
