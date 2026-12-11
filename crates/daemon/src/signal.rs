use tokio::sync::mpsc;
use wellbeing_core::{AppClass, BlockReason, DomainPattern, Uid};

/// Send a state-transition signal (`AppBlocked`/`DomainBlocked`/
/// `BridgeStatusChanged`). Transitions are emitted once and never
/// re-sent, so dropping one would desync consumers until an
/// unrelated refetch: try first, then await capacity instead.
pub async fn send_transition(tx: &mpsc::Sender<DaemonSignal>, signal: DaemonSignal) {
    match tx.try_send(signal) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Closed(_)) => {}
        Err(mpsc::error::TrySendError::Full(signal)) => {
            let _ = tx.send(signal).await;
        }
    }
}

/// Signals emitted by actors and forwarded to D-Bus by main.rs.
#[derive(Debug, Clone)]
pub enum DaemonSignal {
    AppBlocked {
        uid: Uid,
        app_class: AppClass,
        blocked: bool,
        reason: BlockReason,
    },
    DomainBlocked {
        uid: Uid,
        domain: DomainPattern,
        blocked: bool,
        reason: BlockReason,
    },
    PolicyChanged {
        uid: Uid,
    },
    UsageUpdated {
        uid: Uid,
    },
    /// Browser-bridge registration state for `uid` changed;
    /// `connected` is the registry truth re-read after the change.
    BridgeStatusChanged {
        uid: Uid,
        connected: bool,
    },
}
