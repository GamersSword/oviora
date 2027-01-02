//! Oviora's platform client (`src/platform/OvioraServer.cpp`, `DiscordPresence.cpp`,
//! `PsnRelayBridge.cpp`, `MessageCenter.cpp`, and `SecretStore.cpp`).
//!
//! The network-free logic (`server`, `messaging`, `update`, `discord`, `relay`, `ini`, `store`,
//! `secret`) builds everywhere, including `aarch64-linux-android`. The `service` feature (default)
//! adds the networked half: the pinned-TLS API client (`http`), the update check, Discord pipe I/O and
//! [`service::PlatformService`], the tokio service the UI binds to.
//!
//! `unsafe` is denied crate-wide; the only exception is the DPAPI call site in `secret`.
#![deny(unsafe_code)]

mod deflate;
pub mod discord;
pub mod ini;
pub mod messaging;
pub mod relay;
pub mod secret;
pub mod server;
pub mod store;
pub mod update;
pub mod util;

#[cfg(feature = "service")]
pub mod discord_ipc;
#[cfg(feature = "service")]
pub mod http;
#[cfg(feature = "service")]
mod msgcenter;
#[cfg(feature = "service")]
pub mod names;
#[cfg(feature = "service")]
pub mod service;
#[cfg(feature = "service")]
pub mod update_check;
// paket: downloading and installing the signed release (the C++ applyUpdate)
#[cfg(feature = "service")]
pub mod update_install;

pub use util::crc32;

#[cfg(feature = "service")]
pub use service::{PlatformEvent, PlatformService, PlatformSnapshot, PsnRelayClient, ServiceConfig};
