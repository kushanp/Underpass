//! The loopback HTTP RPC interface (FR-57 to FR-59, NFR-31, NFR-32, IF-1).
//!
//! A scripting and health-check surface for the client. It is **off by
//! default** and, when on, binds `127.0.0.1` only, so the default install has
//! no listening TCP port at all (C-8). Every request needs a 32-byte secret
//! token compared in constant time.
//!
//! The split is deliberate:
//! - [`auth`] — the token, its stored hash, and the rate limiter.
//! - [`server`] — a small HTTP/1.1 reader and the four access checks.
//! - [`endpoints`] — the request-to-action mapping and a tiny JSON writer.
//!
//! The server never touches torrent state directly. A request becomes an
//! [`endpoints::RpcAction`] that the engine carries out, so the RPC layer and
//! the engine share no mutable state (FR-42, D-11).
#![forbid(unsafe_code)]

pub mod auth;
pub mod endpoints;
pub mod server;

pub use auth::{RateLimiter, Secret, RATE_LIMIT_PER_SECOND, TOKEN_BYTES};
pub use endpoints::{
    added_response, dispatch, error_response, health_response, list_response, ok_response,
    torrents_response, RpcAction, TorrentSummary,
};
pub use server::{Refusal, Request, Response, RpcServer, RpcStats, DEFAULT_PORT, MAX_BODY_BYTES};

/// A generated secret, as hex, for the settings dialog (FR-58). `None` when
/// the OS has no random bytes to give.
pub fn new_token() -> Option<String> {
    Secret::generate().map(|s| s.plaintext().to_string())
}
