//! wellbeing-bridge — native-messaging host between the browser
//! extension and the wellbeing daemon (`org.wellbeing.v1.Bridge`).
//!
//! The browser spawns this process per `connectNative` call; it speaks
//! length-prefixed JSON on stdin/stdout and exposes the bridge D-Bus
//! interface on both the system and session bus connections, mirroring
//! the compositor plugin's dual-bus lifecycle.

pub mod bridge_server;
pub mod bus_resolution;
pub mod daemon_client;
pub mod domain;
pub mod extension_msg;
pub mod focused;
pub mod install;
pub mod native_messaging;
