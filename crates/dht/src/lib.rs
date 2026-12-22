//! Mainline DHT (BitTorrent DHT, BEP 5) for peer discovery (FR-17).
//!
//! The DHT is how a client finds peers when a torrent has no working tracker
//! and how a magnet link resolves its metadata. It is also the one discovery
//! subsystem whose size is not fixed by the number of torrents, so the routing
//! table and the token cache are **bounded** here (NFR-8): the table stops
//! adding buckets at 1 024 × 32 contacts rather than growing with the peers
//! the client meets.
//!
//! The split is:
//! - [`protocol`] — KRPC bencode messages, encode and decode, with a size cap
//!   that a hostile node cannot exceed (NFR-25, NFR-26).
//! - [`routing`] — the bounded k-bucket table, the bootstrap list, and the
//!   token cache.
//! - [`client`] — the query state machine: bootstrap, `get_peers`,
//!   `announce_peer`, and `ping`.
//!
//! The client performs no I/O. The engine owns the UDP socket and feeds
//! datagrams in and drains the outbox out, which keeps the discovery layer
//! thread-free (NFR-13).
#![forbid(unsafe_code)]

pub mod client;
pub mod protocol;
pub mod routing;
pub mod secure;
pub mod transport;

pub use client::{Dht, DhtCounters, Lookup, Outbox};
pub use protocol::{
    CompactInfo, CompactNode, Message, NodeId, ProtocolError, QueryKind, QueryType,
};
pub use routing::{Bootstrap, Contact, RoutingTable};
pub use transport::{DhtSocket, SocketError};
