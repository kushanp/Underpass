//! Global memory accountant (NFR-7, AC-5).
//!
//! Every piece block, peer buffer, and connection record is a counted
//! reservation against one budget. When a pool is exhausted the reservation
//! fails, and the caller refuses the work rather than growing. That is what
//! makes the footprint targets in NFR-1..NFR-3 enforceable rather than
//! aspirational.
//!
//! A `Budget` is always created through [`Budget::leaked`], which returns a
//! `&'static Budget`. Reservations hold that `'static` reference so they can
//! release on drop without needing a lifetime channel back to the owner.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// The pool a reservation is drawn against (FR-6, NFR-6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Pool {
    /// Piece blocks in flight between peers and disk.
    Blocks,
    /// Per-peer read/write buffers.
    PeerBuffers,
    /// Connection bookkeeping.
    Connections,
    /// Cached inflight metadata (FR-21, D-6).
    Metadata,
    /// Anything not otherwise classified.
    Other,
}

impl Pool {
    pub const ALL: [Pool; 5] = [
        Pool::Blocks,
        Pool::PeerBuffers,
        Pool::Connections,
        Pool::Metadata,
        Pool::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Pool::Blocks => "blocks",
            Pool::PeerBuffers => "peer_buffers",
            Pool::Connections => "connections",
            Pool::Metadata => "metadata",
            Pool::Other => "other",
        }
    }

    fn index(self) -> usize {
        match self {
            Pool::Blocks => 0,
            Pool::PeerBuffers => 1,
            Pool::Connections => 2,
            Pool::Metadata => 3,
            Pool::Other => 4,
        }
    }
}

const POOL_COUNT: usize = 5;

/// A live reservation. Dropping it returns the bytes to the budget, so the
/// accounting cannot leak across an early return or a panic.
#[derive(Debug)]
pub struct Reservation {
    pool: Pool,
    bytes: usize,
    budget: &'static Budget,
}

impl Reservation {
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn pool(&self) -> Pool {
        self.pool
    }

    /// Grow this reservation by `extra` bytes, or leave it unchanged and
    /// return false when the pool cannot cover them (NFR-7).
    ///
    /// A peer buffer grows and shrinks with the traffic, so it is held as one
    /// reservation resized in place rather than a pile of small ones.
    pub fn try_grow(&mut self, extra: usize) -> bool {
        if extra == 0 {
            return true;
        }
        if self.budget.take(self.pool, extra as u64) {
            self.bytes += extra;
            true
        } else {
            false
        }
    }

    /// Make this reservation exactly `bytes`, growing or shrinking it.
    /// Returns false, leaving it unchanged, when growth is refused.
    pub fn try_resize(&mut self, bytes: usize) -> bool {
        if bytes >= self.bytes {
            self.try_grow(bytes - self.bytes)
        } else {
            self.shrink_to(bytes);
            true
        }
    }

    /// Return everything above `bytes` to the pool (NFR-5).
    pub fn shrink_to(&mut self, bytes: usize) {
        if bytes < self.bytes {
            self.budget.give_back(self.pool, (self.bytes - bytes) as u64);
            self.bytes = bytes;
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.release(self.pool, self.bytes);
    }
}

/// Live counters for one pool, for the status bar and support bundles (§5.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    pub limit_bytes: u64,
    pub live_bytes: u64,
    pub live_count: u32,
    pub high_water_bytes: u64,
    pub refused_count: u64,
}

/// The smallest block pool a setting may ask for (§7 "Block pool").
pub const BLOCKS_FLOOR: u64 = 8 * 1024 * 1024;
/// The smallest peer buffer pool a setting may ask for (NFR-6).
pub const PEER_BUFFERS_FLOOR: u64 = 8 * 1024 * 1024;

/// Per-pool ceilings (NFR-6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Piece block pool: pieces being assembled in memory before they are
    /// hashed and written. Default 64 MiB, floor 8 MiB (§7, NFR-6).
    ///
    /// It was 8 MiB, which holds only 32 pieces of 256 KiB: a download with
    /// that many pieces open could not start another, so the pool, not the
    /// peers, set the speed. A torrent with 16 MiB pieces could not hold even
    /// one.
    pub blocks: u64,
    /// Peer send and receive buffers across every connection. Default
    /// 64 MiB, floor 8 MiB (NFR-6).
    pub peer_buffers: u64,
    /// Counted in slots rather than bytes; 1 slot per connection record.
    /// Every torrent's connections draw on it (NFR-3, NFR-7).
    pub connections: u64,
    /// Cached inflight metadata (§5.2: 1 MiB total).
    pub metadata: u64,
    pub other: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            blocks: 64 * 1024 * 1024,
            peer_buffers: 64 * 1024 * 1024,
            connections: 2048,
            metadata: 1024 * 1024,
            other: 2 * 1024 * 1024,
        }
    }
}

impl Limits {
    pub fn get(&self, pool: Pool) -> u64 {
        match pool {
            Pool::Blocks => self.blocks,
            Pool::PeerBuffers => self.peer_buffers,
            Pool::Connections => self.connections,
            Pool::Metadata => self.metadata,
            Pool::Other => self.other,
        }
    }
}

struct Counters {
    limit: AtomicU64,
    live_bytes: AtomicU64,
    live_count: AtomicU32,
    high_water: AtomicU64,
    refused: AtomicU64,
}

impl Counters {
    const fn new() -> Self {
        Self {
            limit: AtomicU64::new(0),
            live_bytes: AtomicU64::new(0),
            live_count: AtomicU32::new(0),
            high_water: AtomicU64::new(0),
            refused: AtomicU64::new(0),
        }
    }
}

/// The global accountant. Always used through a `&'static` reference.
pub struct Budget {
    pools: [Counters; POOL_COUNT],
    total_refused: AtomicU64,
}

// Every field is an atomic, so `Budget` is `Send` and `Sync` without an
// `unsafe impl`; this fails to compile if a field ever stops being either.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Budget>();
};

impl std::fmt::Debug for Budget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Budget")
            .field("total_refused", &self.total_refused.load(Ordering::Relaxed))
            .finish()
    }
}

impl Budget {
    /// Build a budget with the given ceilings and return it with `'static`
    /// storage duration.
    ///
    /// The allocation is intentionally leaked: reservations hold a reference
    /// to the budget, and there is exactly one budget per process (plus one per
    /// budget test), so the total leaked is a few hundred bytes.
    pub fn leaked(limits: Limits) -> &'static Budget {
        let pools: [Counters; POOL_COUNT] = [const { Counters::new() }; POOL_COUNT];
        for pool in Pool::ALL {
            pools[pool.index()].limit.store(limits.get(pool), Ordering::Relaxed);
        }
        Box::leak(Box::new(Budget {
            pools,
            total_refused: AtomicU64::new(0),
        }))
    }

    /// Attempt to reserve `bytes` from `pool`.
    ///
    /// Returns `None` when the pool is already at its limit. Callers must treat
    /// that as backpressure and refuse the new connection or block rather than
    /// proceeding unaccounted (NFR-7, AC-5).
    pub fn try_reserve(&'static self, pool: Pool, bytes: usize) -> Option<Reservation> {
        let c = &self.pools[pool.index()];
        // A zero-byte reservation would defeat the counter, so it is refused
        // like any other over-limit request.
        if bytes == 0 {
            self.record_refusal(c);
            return None;
        }
        if !self.take(pool, bytes as u64) {
            return None;
        }
        c.live_count.fetch_add(1, Ordering::Relaxed);
        Some(Reservation {
            pool,
            bytes,
            budget: self,
        })
    }

    /// Change a pool's ceiling at run time, from the settings (NFR-6).
    ///
    /// The block and peer buffer pools never go below their floors. Lowering
    /// a ceiling under what is live refuses new reservations until enough
    /// are released; nothing live is taken back.
    pub fn set_limit(&self, pool: Pool, bytes: u64) -> u64 {
        let floor = match pool {
            Pool::Blocks => BLOCKS_FLOOR,
            Pool::PeerBuffers => PEER_BUFFERS_FLOOR,
            _ => 1,
        };
        let limit = bytes.max(floor);
        self.pools[pool.index()].limit.store(limit, Ordering::Relaxed);
        limit
    }

    /// The ceiling a pool is held to now.
    pub fn limit(&self, pool: Pool) -> u64 {
        self.pools[pool.index()].limit.load(Ordering::Relaxed)
    }

    /// Count `want` more bytes against `pool`, or refuse without changing
    /// anything.
    fn take(&self, pool: Pool, want: u64) -> bool {
        let c = &self.pools[pool.index()];
        // Compare-and-swap loop so concurrent reservations cannot overshoot the
        // limit between the load and the store.
        let mut current = c.live_bytes.load(Ordering::Acquire);
        let next = loop {
            let candidate = current.saturating_add(want);
            if candidate > c.limit.load(Ordering::Relaxed) {
                self.record_refusal(c);
                return false;
            }
            match c.live_bytes.compare_exchange_weak(
                current,
                candidate,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break candidate,
                Err(observed) => current = observed,
            }
        };
        let mut hw = c.high_water.load(Ordering::Relaxed);
        while next > hw {
            match c.high_water.compare_exchange_weak(
                hw,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(observed) => hw = observed,
            }
        }
        true
    }

    /// Return part of a reservation's bytes without ending it.
    fn give_back(&self, pool: Pool, bytes: u64) {
        self.pools[pool.index()]
            .live_bytes
            .fetch_sub(bytes, Ordering::AcqRel);
    }

    /// Reserve one connection slot (NFR-13 caps live connections).
    pub fn try_reserve_connection(&'static self) -> Option<Reservation> {
        self.try_reserve(Pool::Connections, 1)
    }

    pub fn live_bytes(&self, pool: Pool) -> u64 {
        self.pools[pool.index()].live_bytes.load(Ordering::Relaxed)
    }

    pub fn live_count(&self, pool: Pool) -> u32 {
        self.pools[pool.index()].live_count.load(Ordering::Relaxed)
    }

    /// Total live bytes across every pool.
    pub fn total_live(&self) -> u64 {
        Pool::ALL
            .iter()
            .map(|p| self.live_bytes(*p))
            .fold(0u64, |a, b| a.saturating_add(b))
    }

    /// Reservations refused since startup (§5.4).
    pub fn total_refused(&self) -> u64 {
        self.total_refused.load(Ordering::Relaxed)
    }

    /// True when a pool cannot satisfy another reservation right now.
    pub fn is_exhausted(&self, pool: Pool) -> bool {
        let c = &self.pools[pool.index()];
        c.live_bytes.load(Ordering::Relaxed) >= c.limit.load(Ordering::Relaxed)
    }

    pub fn stats(&self, pool: Pool) -> PoolStats {
        let c = &self.pools[pool.index()];
        PoolStats {
            limit_bytes: c.limit.load(Ordering::Relaxed),
            live_bytes: c.live_bytes.load(Ordering::Relaxed),
            live_count: c.live_count.load(Ordering::Relaxed),
            high_water_bytes: c.high_water.load(Ordering::Relaxed),
            refused_count: c.refused.load(Ordering::Relaxed),
        }
    }

    /// True when every pool is at zero, used by the idle sweep (NFR-5).
    pub fn is_quiescent(&self) -> bool {
        Pool::ALL
            .iter()
            .all(|p| self.live_bytes(*p) == 0 && self.live_count(*p) == 0)
    }

    fn record_refusal(&self, c: &Counters) {
        c.refused.fetch_add(1, Ordering::Relaxed);
        self.total_refused.fetch_add(1, Ordering::Relaxed);
    }

    /// Release bytes reserved earlier. Called by `Reservation::drop`.
    fn release(&self, pool: Pool, bytes: usize) {
        let c = &self.pools[pool.index()];
        // fetch_sub cannot underflow: every release pairs with a successful
        // reserve, which is what created this reservation.
        c.live_bytes.fetch_sub(bytes as u64, Ordering::AcqRel);
        c.live_count.fetch_sub(1, Ordering::Relaxed);
    }
}

use std::sync::OnceLock;

/// The process-wide budget (FR-6, NFR-7).
pub fn current() -> &'static Budget {
    static PROCESS: OnceLock<&'static Budget> = OnceLock::new();
    PROCESS.get_or_init(|| Budget::leaked(Limits::default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    fn budget_with(blocks: u64) -> &'static Budget {
        Budget::leaked(Limits {
            blocks,
            ..Default::default()
        })
    }

    #[test]
    fn reserve_and_release_round_trip() {
        let b = budget_with(1024);
        assert_eq!(b.live_bytes(Pool::Blocks), 0);
        let r = b.try_reserve(Pool::Blocks, 512).unwrap();
        assert_eq!(b.live_bytes(Pool::Blocks), 512);
        assert_eq!(b.live_count(Pool::Blocks), 1);
        drop(r);
        assert_eq!(b.live_bytes(Pool::Blocks), 0);
        assert_eq!(b.live_count(Pool::Blocks), 0);
    }

    #[test]
    fn refuses_past_the_limit_instead_of_growing() {
        let b = budget_with(1000);
        let a = b.try_reserve(Pool::Blocks, 600).unwrap();
        // 600 + 500 exceeds 1000, so the second reservation must fail.
        assert!(b.try_reserve(Pool::Blocks, 500).is_none());
        assert_eq!(b.live_bytes(Pool::Blocks), 600, "live bytes unchanged");
        assert_eq!(b.total_refused(), 1);
        // Room remains, so the pool is not yet exhausted; a smaller request
        // still succeeds.
        assert!(!b.is_exhausted(Pool::Blocks));
        let small = b.try_reserve(Pool::Blocks, 400).unwrap();
        // Now it is full.
        assert!(b.is_exhausted(Pool::Blocks));
        assert!(b.try_reserve(Pool::Blocks, 1).is_none());
        drop((a, small));
        assert!(!b.is_exhausted(Pool::Blocks));
    }

    #[test]
    fn exact_fit_is_allowed() {
        let b = budget_with(1000);
        let a = b.try_reserve(Pool::Blocks, 500).unwrap();
        let c = b.try_reserve(Pool::Blocks, 500).unwrap();
        assert_eq!(b.live_bytes(Pool::Blocks), 1000);
        assert!(b.try_reserve(Pool::Blocks, 1).is_none());
        drop((a, c));
        assert_eq!(b.live_bytes(Pool::Blocks), 0);
    }

    #[test]
    fn zero_byte_reservations_are_refused() {
        let b = budget_with(1000);
        assert!(b.try_reserve(Pool::Blocks, 0).is_none());
    }

    #[test]
    fn pools_are_accounted_separately() {
        let b = budget_with(1000);
        let blocks = b.try_reserve(Pool::Blocks, 900).unwrap();
        // Metadata has its own limit, so a large request still succeeds.
        let meta = b.try_reserve(Pool::Metadata, 500_000).unwrap();
        assert_eq!(b.live_bytes(Pool::Metadata), 500_000);
        drop((blocks, meta));
        assert!(b.is_quiescent());
    }

    #[test]
    fn many_reservations_accumulate_and_release() {
        let b = budget_with(10_000);
        let held: Vec<_> = (0..10)
            .map(|_| b.try_reserve(Pool::Blocks, 1000).unwrap())
            .collect();
        assert_eq!(b.live_count(Pool::Blocks), 10);
        assert!(b.try_reserve(Pool::Blocks, 1).is_none());
        drop(held);
        assert_eq!(b.live_count(Pool::Blocks), 0);
        assert_eq!(b.total_live(), 0, "no bytes leak across a full cycle");
    }

    #[test]
    fn total_refused_accumulates() {
        let b = budget_with(100);
        assert!(b.try_reserve(Pool::Blocks, 200).is_none());
        assert!(b.try_reserve(Pool::Blocks, 200).is_none());
        assert_eq!(b.total_refused(), 2);
        assert_eq!(b.stats(Pool::Blocks).refused_count, 2);
    }

    #[test]
    fn high_water_records_the_peak() {
        let b = budget_with(10_000);
        let a = b.try_reserve(Pool::Blocks, 4_000).unwrap();
        drop(a);
        let c = b.try_reserve(Pool::Blocks, 1_000).unwrap();
        let stats = b.stats(Pool::Blocks);
        assert_eq!(stats.high_water_bytes, 4_000, "high water is a maximum");
        assert_eq!(stats.live_bytes, 1_000);
        assert_eq!(stats.limit_bytes, 10_000);
        drop(c);
    }

    #[test]
    fn connection_slots_are_counted() {
        let b = Budget::leaked(Limits {
            connections: 3,
            ..Default::default()
        });
        let a = b.try_reserve_connection().unwrap();
        let c = b.try_reserve_connection().unwrap();
        let d = b.try_reserve_connection().unwrap();
        assert_eq!(b.live_count(Pool::Connections), 3);
        assert!(b.try_reserve_connection().is_none(), "4th slot refused");
        drop((a, c, d));
        assert_eq!(b.live_count(Pool::Connections), 0);
    }

    #[test]
    fn concurrent_reservations_never_overshoot() {
        let b = budget_with(10_000);
        let arc = Arc::new(b);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let b = Arc::clone(&arc);
                thread::spawn(move || {
                    let mut held = Vec::new();
                    for _ in 0..50 {
                        if let Some(r) = b.try_reserve(Pool::Blocks, 256) {
                            // The invariant under test: never above the limit.
                            assert!(b.live_bytes(Pool::Blocks) <= 10_000);
                            held.push(r);
                        }
                    }
                    held
                })
            })
            .collect();
        let all: Vec<_> = handles
            .into_iter()
            .flat_map(|h| h.join().expect("worker thread"))
            .collect();
        assert!(
            b.live_bytes(Pool::Blocks) <= 10_000,
            "the limit was exceeded at least once"
        );
        drop(all);
        assert_eq!(b.live_bytes(Pool::Blocks), 0);
    }

    #[test]
    fn default_limits_match_the_spec() {
        let l = Limits::default();
        assert_eq!(l.blocks, 64 * 1024 * 1024, "default 64 MiB block pool");
        assert_eq!(l.peer_buffers, 64 * 1024 * 1024, "default 64 MiB peer buffers");
        assert_eq!(l.metadata, 1024 * 1024, "1 MiB metadata cache");
    }

    #[test]
    fn a_reservation_grows_and_shrinks_in_place() {
        let b = budget_with(1000);
        let mut r = b.try_reserve(Pool::Blocks, 100).unwrap();
        assert!(r.try_grow(400));
        assert_eq!((r.bytes(), b.live_bytes(Pool::Blocks)), (500, 500));
        // Growth past the ceiling is refused and changes nothing.
        assert!(!r.try_grow(600));
        assert_eq!((r.bytes(), b.live_bytes(Pool::Blocks)), (500, 500));
        assert_eq!(b.total_refused(), 1);
        r.shrink_to(200);
        assert_eq!((r.bytes(), b.live_bytes(Pool::Blocks)), (200, 200));
        assert!(r.try_resize(900));
        assert_eq!(b.live_bytes(Pool::Blocks), 900);
        assert_eq!(b.live_count(Pool::Blocks), 1, "still one reservation");
        drop(r);
        assert_eq!(b.live_bytes(Pool::Blocks), 0);
        assert_eq!(b.live_count(Pool::Blocks), 0);
    }

    #[test]
    fn a_limit_set_at_run_time_keeps_its_floor() {
        let b = budget_with(1000);
        assert_eq!(b.set_limit(Pool::Blocks, 1), BLOCKS_FLOOR);
        assert_eq!(b.set_limit(Pool::PeerBuffers, 1), PEER_BUFFERS_FLOOR);
        assert_eq!(b.set_limit(Pool::Blocks, 100 << 20), 100 << 20);
        assert_eq!(b.limit(Pool::Blocks), 100 << 20);
        assert_eq!(b.set_limit(Pool::Connections, 10), 10);
        let held: Vec<_> = (0..10).map(|_| b.try_reserve_connection().unwrap()).collect();
        assert!(b.try_reserve_connection().is_none(), "the eleventh is refused");
        drop(held);
    }

    #[test]
    fn process_budget_is_a_singleton() {
        let a = current() as *const Budget;
        let b = current() as *const Budget;
        assert_eq!(a, b);
        assert_eq!(a, current() as *const Budget);
    }
}

