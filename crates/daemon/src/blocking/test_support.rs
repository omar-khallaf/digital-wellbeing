//! Shared test helpers for the blocking/enforcement feature.
//!
//! Provides [`MockPlatform`], [`setup`], and [`dt`] used by
//! persistence and core test modules. Only compiled in `#[cfg(test)]`.

#![cfg(test)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, TimeZone, Utc};
use tempfile::TempDir;
use tokio::sync::RwLock;
use tokio::sync::mpsc;
use wellbeing_core::{
    AppClass, BlockedAppEntry, BlockedDomainEntry, DomainPattern, Uid, VirtualClock,
};

use crate::blocking::EnforcerActor;
use crate::platform::{Platform, PlatformEvent, PluginRegistry};
use crate::signal::DaemonSignal;
use crate::store::{DbPool, StoreBuilder};

pub struct MockPlatform {
    registry: Arc<RwLock<PluginRegistry>>,
    notify_calls: AtomicU64,
}

impl MockPlatform {
    pub fn new() -> Self {
        Self {
            registry: Arc::new(RwLock::new(PluginRegistry::new())),
            notify_calls: AtomicU64::new(0),
        }
    }

    /// Number of `notify` calls received (notification-throttle tests).
    pub fn notify_calls(&self) -> u64 {
        self.notify_calls.load(Ordering::Relaxed)
    }
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl Platform for MockPlatform {
    type EventStream = tokio_stream::wrappers::ReceiverStream<PlatformEvent>;

    async fn notify(&self, _title: &str, _body: &str) -> anyhow::Result<()> {
        self.notify_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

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
    );

    (tmp, pool, actor, signal_rx, blocked_domains)
}
