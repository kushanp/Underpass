//! The engine: joins `select`, `peer`, and `disk` into a working download
//! (FR-7, FR-15, FR-16, FR-26, NFR-7, NFR-23).
//!
//! - [`TorrentEngine`] owns one torrent's selection, assembly, and verification
//!   and performs no I/O of its own, so the whole download path is testable
//!   without a socket.
//! - [`Session`] owns the TCP connections and drives the tick loop
//!   (FR-26, NFR-13).
//! - [`transport`] moves framed bytes and enforces the message size cap
//!   (NFR-32).
//!
//! The three crates below it are unchanged: `select` chooses, `peer` speaks
//! the protocol, `disk` owns the bytes.
#![forbid(unsafe_code)]

pub mod choke;
pub mod dht_driver;
pub mod guard;
pub mod link;
pub mod listener;
pub mod lsd_driver;
pub mod layer_exchange;
pub mod metadata_exchange;
pub mod mse;
pub mod nat_driver;
pub mod net;
pub mod rate;
pub mod reputation;
pub mod config;
pub mod session;
pub mod transport;
pub mod udp;

pub use dht_driver::{DhtConfig, DhtDriver, DriverStats};
pub use link::PeerLink;
pub use listener::SessionListener;
pub use lsd_driver::{LsdConfig, LsdDriver, LsdStats};
pub use layer_exchange::{LayerExchange, LayerStep};
pub use metadata_exchange::{MetadataExchange, Step as MetadataStep};
pub use config::Config;
pub use nat_driver::{NatConfig, NatDriver, NatStats};
pub use rate::{Limits, SharedLimits, TokenBucket};
pub use session::{Session, SessionConfig, SessionReport};
pub use transport::{PeerListener, TcpTransport, TransportError};

mod core;
pub use core::*;

/// A stable 20-byte client id (FR-27). The prefix is configurable per
/// REQUIREMENTS.md; the default is the spec's client id with random bytes
/// appended, so two clients never collide.
pub fn make_client_id(prefix: &str) -> [u8; 20] {
    let mut id = [0u8; 20];
    let prefix_bytes = prefix.as_bytes();
    let n = prefix_bytes.len().min(8);
    id[..n].copy_from_slice(&prefix_bytes[..n]);
    // The remaining bytes are random, seeded from the clock and the address of
    // a heap allocation so two processes starting together differ.
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ (Box::into_raw(Box::new(0u8)) as u64);
    let mut state = seed | 1;
    for slot in id[n..].iter_mut() {
        // A small xorshift is enough: the id only needs to differ between
        // concurrent clients, not resist an attacker.
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *slot = (state >> 24) as u8;
    }
    id
}
