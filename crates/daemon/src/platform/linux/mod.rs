use std::sync::Arc;

use futures::Stream;
use tokio::sync::RwLock;

use crate::platform::{Platform, PlatformEvent};

mod bridge;
mod manager;

pub use bridge::{
    BridgeManagerProxy, BridgeProbeClient, DomainEventStream, ProbeOutcome, parse_domain_event,
};
pub use manager::{ManagerClient, ManagerProxy, PluginRegistry};

/// Capacity of the unified platform-event channel. Matches the
/// per-plugin (manager) and per-bridge (controller) channels feeding
/// it: backpressure propagates to the plugin/bridge signal tasks
/// (`send().await`) instead of queueing unboundedly in RAM.
pub(crate) const EVENT_CHANNEL_CAPACITY: usize = 256;

pub struct LinuxPlatform {
    registry: Arc<RwLock<PluginRegistry>>,
    event_tx: tokio::sync::mpsc::Sender<PlatformEvent>,
}

impl Platform for LinuxPlatform {
    type EventStream = tokio_stream::wrappers::ReceiverStream<PlatformEvent>;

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

    pub fn build(
        self,
    ) -> (
        LinuxPlatform,
        impl Stream<Item = PlatformEvent> + Send + 'static,
    ) {
        let (event_tx, event_rx) =
            tokio::sync::mpsc::channel::<PlatformEvent>(EVENT_CHANNEL_CAPACITY);
        let registry = Arc::new(RwLock::new(PluginRegistry::new()));

        let platform = LinuxPlatform { registry, event_tx };

        (
            platform,
            tokio_stream::wrappers::ReceiverStream::new(event_rx),
        )
    }
}

impl Default for LinuxPlatformBuilder {
    fn default() -> Self {
        Self::new()
    }
}
