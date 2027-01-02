//! Remote Play over PSN (chiaki-ng's `holepunch.c`): the PSN session through the Oviora server's relay,
//! our address candidates (LAN address, STUN, port guessing), the UDP hole punch with the console for
//! the control and the data connection.

pub mod direct;
pub mod link;
pub mod msg;
pub mod net;
pub mod notify;
pub mod session;
pub mod stun;

pub use oviora_platform::names;
