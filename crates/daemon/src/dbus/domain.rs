//! Domain types for the D-Bus interface module.

use wellbeing_core::{AppClass, BlockedAppEntry, BlockedDomainEntry, DomainPattern, Uid};

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Blocked apps shared across the daemon.
pub type BlockedAppsMap = Arc<RwLock<HashMap<Uid, HashMap<AppClass, BlockedAppEntry>>>>;

/// Blocked domains shared across the daemon. Empty until domain evaluation
/// populates it; the D-Bus surface reads it exactly like apps.
pub type BlockedDomainsMap = Arc<RwLock<HashMap<Uid, HashMap<DomainPattern, BlockedDomainEntry>>>>;
