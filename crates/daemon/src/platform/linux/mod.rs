use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use futures::Stream;
use tokio::sync::RwLock;
use zbus::proxy;
use zvariant::Value;

use crate::bus_resolution::BusMode;
use crate::platform::{Platform, PlatformEvent};

mod bridge;
mod manager;

pub use bridge::{
    BridgeManagerProxy, BridgeProbeClient, DomainEventStream, ProbeOutcome, parse_domain_event,
};
pub use manager::{ManagerClient, ManagerProxy, PluginRegistry};

#[proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<String, Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
}

/// Capacity of the unified platform-event channel. Matches the
/// per-plugin (manager) and per-bridge (controller) channels feeding
/// it: backpressure propagates to the plugin/bridge signal tasks
/// (`send().await`) instead of queueing unboundedly in RAM.
pub(crate) const EVENT_CHANNEL_CAPACITY: usize = 256;

pub struct LinuxPlatform {
    registry: Arc<RwLock<PluginRegistry>>,
    event_tx: tokio::sync::mpsc::Sender<PlatformEvent>,
    session_conn: zbus::Connection,
    /// Lazily built once and reused: a zbus proxy is a thin handle over
    /// the connection, so rebuilding it per notification was pure churn.
    /// Failures are not cached (`get_or_try_init` retries next call).
    notifications: tokio::sync::OnceCell<NotificationsProxy<'static>>,
}

impl Platform for LinuxPlatform {
    type EventStream = tokio_stream::wrappers::ReceiverStream<PlatformEvent>;

    async fn notify(&self, title: &str, body: &str) -> Result<()> {
        let proxy = self
            .notifications
            .get_or_try_init(|| NotificationsProxy::new(&self.session_conn))
            .await?;
        proxy
            .notify(
                "digital-wellbeing",
                0,
                "",
                title,
                body,
                &[],
                HashMap::new(),
                -1,
            )
            .await?;
        Ok(())
    }

    fn registry(&self) -> Arc<RwLock<PluginRegistry>> {
        self.registry.clone()
    }
}

impl LinuxPlatform {
    pub fn registry(&self) -> Arc<RwLock<PluginRegistry>> {
        self.registry.clone()
    }

    pub fn event_tx(&self) -> tokio::sync::mpsc::Sender<PlatformEvent> {
        self.event_tx.clone()
    }
}

pub struct LinuxPlatformBuilder;

impl LinuxPlatformBuilder {
    pub fn new() -> Self {
        Self
    }

    pub async fn build(
        self,
        bus_mode: BusMode,
    ) -> Result<(
        LinuxPlatform,
        impl Stream<Item = PlatformEvent> + Send + 'static,
    )> {
        let (event_tx, event_rx) =
            tokio::sync::mpsc::channel::<PlatformEvent>(EVENT_CHANNEL_CAPACITY);
        let registry = Arc::new(RwLock::new(PluginRegistry::new()));

        let session_conn = match bus_mode {
            BusMode::System => zbus::Connection::system().await?,
            BusMode::Session => zbus::Connection::session().await?,
        };

        let platform = LinuxPlatform {
            registry,
            event_tx,
            session_conn,
            notifications: tokio::sync::OnceCell::new(),
        };

        Ok((
            platform,
            tokio_stream::wrappers::ReceiverStream::new(event_rx),
        ))
    }
}

impl Default for LinuxPlatformBuilder {
    fn default() -> Self {
        Self::new()
    }
}
