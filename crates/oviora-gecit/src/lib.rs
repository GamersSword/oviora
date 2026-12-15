// SPDX-License-Identifier: GPL-3.0-only

//! Oviora web Remote Play gateway (`oviora-gecit`).
//!
//! Phase 2a (pure logic): INI/env configuration, DataChannel binary/JSON protocol, Annex-B
//! parameter-set cache & parser, capacity admission estimator, and pure PHP API payload builders.
//!
//! Phase 2b (WebRTC & runtime): `str0m` sans-IO WebRTC session (`session`), `VideoSource`
//! abstraction with `--deneme-kaynak` file source (`video_source`), async `reqwest`+`rustls`
//! PHP client and session manager (`manager`), and file/console/crash logging (`log`).

#![deny(unsafe_code)]

pub mod capacity;
pub mod config;
pub mod log;
pub mod manager;
pub mod php_client;
pub mod protocol;
#[cfg(feature = "ps5")]
pub mod ps5_source;
pub mod relay_cache;
pub mod session;
pub mod video_source;
