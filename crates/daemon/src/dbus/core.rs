//! Core D-Bus utilities — authentication and authorization helpers.

use std::collections::HashMap;

use tokio::sync::Mutex;
use wellbeing_core::Uid;
use zbus::fdo;

/// Per-interface `sender → uid` cache.
///
/// A bus unique name belongs to exactly one connection for the bus's
/// lifetime and that connection's uid never changes, so a resolved
/// mapping stays valid for the life of the serving connection. The
/// cache lives on [`crate::dbus::DaemonInterface`] (one instance per
/// serving connection; the watchdog builds a fresh interface on
/// re-acquisition), so no global state is involved. Entries are added
/// only after a successful `GetConnectionUnixUser` round-trip, hence a
/// cache hit is behavior-identical to the call it replaces — validation
/// order (sender present → resolve uid) and error mapping are unchanged.
#[derive(Default)]
pub(crate) struct AuthCache {
    senders: Mutex<HashMap<String, Uid>>,
}

impl AuthCache {
    /// Resolve the caller's uid from the message header, using the
    /// cache when this sender was already resolved on this connection.
    pub(crate) async fn authenticate(
        &self,
        conn: &zbus::Connection,
        header: zbus::message::Header<'_>,
    ) -> Result<Uid, zbus::fdo::Error> {
        let sender = header
            .sender()
            .ok_or_else(|| {
                tracing::error!("no sender in message header");
                fdo::Error::Failed("internal error".into())
            })?
            .to_owned();
        if let Some(uid) = self.cached(sender.as_str()).await {
            return Ok(uid);
        }
        // Allocate the cache key only on this miss path (first call
        // per sender); hits above borrow the header's string.
        let key = sender.as_str().to_owned();
        let uid = Self::fetch_uid(conn, sender).await?;
        self.store(key, uid).await;
        Ok(uid)
    }

    /// One `GetConnectionUnixUser` round-trip for `sender`.
    async fn fetch_uid(
        conn: &zbus::Connection,
        sender: zbus::names::UniqueName<'static>,
    ) -> Result<Uid, zbus::fdo::Error> {
        let proxy = zbus::fdo::DBusProxy::new(conn).await.map_err(|e| {
            tracing::error!(error = %e, "failed to create DBus proxy for auth");
            fdo::Error::Failed("internal error".into())
        })?;
        let uid = proxy
            .get_connection_unix_user(sender.into())
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "GetConnectionUnixUser failed");
                fdo::Error::Failed("internal error".into())
            })?;
        Ok(Uid(uid))
    }

    async fn cached(&self, sender: &str) -> Option<Uid> {
        self.senders.lock().await.get(sender).copied()
    }

    async fn store(&self, sender: String, uid: Uid) {
        self.senders.lock().await.insert(sender, uid);
    }
}

pub(crate) fn require_root(caller: Uid) -> Result<(), fdo::Error> {
    if caller.0 == 0 {
        Ok(())
    } else {
        Err(fdo::Error::AccessDenied("access denied".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_root_rejects_non_root() {
        let err = require_root(Uid(1000)).unwrap_err();
        assert!(matches!(err, fdo::Error::AccessDenied(_)));
        assert!(require_root(Uid(0)).is_ok());
    }

    #[test]
    fn locally_built_message_has_no_sender() {
        let msg =
            zbus::message::Message::method_call("/org/wellbeing/v1/Controller", "ListPolicies")
                .unwrap()
                .build(&())
                .unwrap();
        let header = msg.header();
        assert!(header.sender().is_none());
    }

    /// Given a stored sender mapping, when the cache is queried, then
    /// the uid resolves per sender and unknown senders miss.
    #[tokio::test]
    async fn auth_cache_resolves_stored_sender_per_name() {
        let cache = AuthCache::default();
        cache.store(":1.42".to_owned(), Uid(1000)).await;
        cache.store(":1.43".to_owned(), Uid(0)).await;

        assert_eq!(cache.cached(":1.42").await, Some(Uid(1000)));
        assert_eq!(cache.cached(":1.43").await, Some(Uid(0)));
        assert_eq!(cache.cached(":1.99").await, None);
    }
}
