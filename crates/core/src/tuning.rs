//! Values an advanced user may tune: buffer sizes, limits and intervals that
//! have a sensible default and no single right answer for every machine.
//!
//! Each is one row of [`ALL`]: its key in the settings table, how the Options
//! dialog shows it, and its bounds. The defaults here are the ones the
//! engine and the disk worker use when nothing is saved, so there is one
//! source for them. Values are stored in plain units (bytes, seconds, a
//! count); `scale` is the size of the unit the dialog shows.

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

/// Which column of the Advanced dialog a value is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Performance,
    Safety,
}

/// One tunable value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tunable {
    /// Its key in the settings table.
    pub key: &'static str,
    /// Its label in the Advanced dialog.
    pub label: &'static str,
    /// The unit the dialog shows, such as "MiB".
    pub unit: &'static str,
    /// One line on what it does.
    pub note: &'static str,
    /// Stored units per unit shown: 1 MiB for a size shown in MiB.
    pub scale: u64,
    /// In stored units, as are the bounds.
    pub default: u64,
    pub min: u64,
    pub max: u64,
    pub group: Group,
}

impl Tunable {
    /// `value` held to the bounds.
    pub fn clamp(&self, value: u64) -> u64 {
        value.clamp(self.min, self.max)
    }

    /// A stored value as the dialog shows it, in whole units.
    pub fn shown(&self, value: u64) -> u64 {
        value / self.scale
    }
}

/// The block pool ceiling: pieces being assembled (§7, NFR-6).
pub const BLOCK_POOL: Tunable = Tunable {
    key: "memory.block_pool_bytes",
    label: "Block pool",
    unit: "MiB",
    note: "Memory for pieces being downloaded. A piece must fit whole.",
    scale: MIB,
    default: 64 * MIB,
    min: 8 * MIB,
    max: 4096 * MIB,
    group: Group::Performance,
};

/// The peer buffer pool ceiling: what every connection may buffer (NFR-6).
pub const PEER_BUFFERS: Tunable = Tunable {
    key: "memory.peer_buffer_bytes",
    label: "Peer buffers",
    unit: "MiB",
    note: "Memory for reading from and sending to peers, all connections together.",
    scale: MIB,
    default: 64 * MIB,
    min: 8 * MIB,
    max: 4096 * MIB,
    group: Group::Performance,
};

/// What one connection may queue for sending before the engine waits
/// (PLAN-architecture.md A3). A peer that stops reading is dropped at four
/// times this, and never below 1 MiB.
pub const SEND_BUFFER: Tunable = Tunable {
    key: "net.send_buffer_bytes",
    label: "Send buffer per peer",
    unit: "KiB",
    note: "Queued upload per connection. Larger helps fast, distant peers.",
    scale: KIB,
    default: 256 * KIB,
    min: 64 * KIB,
    max: 4096 * KIB,
    group: Group::Performance,
};

/// How many connection attempts one torrent may have open at once (FR-26).
pub const HALF_OPEN: Tunable = Tunable {
    key: "net.max_half_open",
    label: "Connection attempts",
    unit: "at once",
    note: "Per torrent. More finds peers sooner; some routers drop many.",
    scale: 1,
    default: 16,
    min: 1,
    max: 256,
    group: Group::Performance,
};

/// Which transport peers are dialled over (PLAN-architecture.md A4).
pub const UTP: Tunable = Tunable {
    key: "net.utp",
    label: "Peer protocol",
    unit: "0 TCP, 1 both, 2 µTP",
    note: "Both: TCP first, µTP when TCP fails. µTP: dial over µTP only.",
    scale: 1,
    default: 1,
    min: 0,
    max: 2,
    group: Group::Performance,
};

/// How often written pieces are synced and recorded as held
/// (PLAN-architecture.md A1).
pub const SYNC_SECONDS: Tunable = Tunable {
    key: "disk.sync_seconds",
    label: "Sync to disk every",
    unit: "seconds",
    note: "A crash loses at most this much progress, which is fetched again.",
    scale: 1,
    default: 5,
    min: 1,
    max: 300,
    group: Group::Performance,
};

/// How much may be written before a sync, whatever the time.
pub const SYNC_BYTES: Tunable = Tunable {
    key: "disk.sync_bytes",
    label: "or after writing",
    unit: "MiB",
    note: "Whichever comes first. Lower syncs more often.",
    scale: MIB,
    default: 64 * MIB,
    min: 8 * MIB,
    max: 4096 * MIB,
    group: Group::Performance,
};

/// How many failed pieces an address may share with other senders before
/// it is banned from the torrent (PLAN-banning.md). A piece it sent alone,
/// or a block shown wrong by a copy that passed, bans it at once.
pub const BAN_STRIKES: Tunable = Tunable {
    key: "net.ban_strikes",
    label: "Bad pieces before a ban",
    unit: "pieces",
    note: "Shared with other peers. A piece one peer sent alone bans it at once.",
    scale: 1,
    default: 3,
    min: 1,
    max: 20,
    group: Group::Performance,
};

/// Whether peers that send bad data are banned, or only counted and logged.
pub const BAN_BAD_PEERS: Tunable = Tunable {
    key: "net.ban_bad_peers",
    label: "Ban peers sending bad data",
    unit: "0 off, 1 on",
    note: "Off only logs them, for a torrent whose data disagrees with its hashes.",
    scale: 1,
    default: 1,
    min: 0,
    max: 1,
    group: Group::Performance,
};

/// Connections one address may hold to one torrent, both directions
/// (PLAN-safety.md S2). Loopback is not limited.
pub const CONNS_PER_IP: Tunable = Tunable {
    key: "net.conns_per_ip",
    label: "Connections per address",
    unit: "per torrent",
    note: "One host cannot take every slot. More helps peers behind one NAT.",
    scale: 1,
    default: 2,
    min: 1,
    max: 16,
    group: Group::Safety,
};

/// Incoming connections one address may hold across every torrent.
pub const INBOUND_PER_IP: Tunable = Tunable {
    key: "net.inbound_per_ip",
    label: "Incoming per address",
    unit: "all torrents",
    note: "Incoming connections one host may hold across every torrent.",
    scale: 1,
    default: 8,
    min: 1,
    max: 64,
    group: Group::Safety,
};

/// Incoming connection attempts one address may make a minute, TCP and
/// µTP, before any handshake is read (PLAN-safety.md S5).
pub const ACCEPTS_PER_MINUTE: Tunable = Tunable {
    key: "net.accepts_per_minute",
    label: "Incoming attempts",
    unit: "per address a minute",
    note: "More attempts than this are refused before the handshake.",
    scale: 1,
    default: 30,
    min: 1,
    max: 600,
    group: Group::Safety,
};

/// Whether local addresses (private, loopback, link-local) named by a
/// tracker, the DHT or another peer are dialled (PLAN-safety.md S4).
pub const LOCAL_PEERS: Tunable = Tunable {
    key: "net.local_peers",
    label: "Local peers from others",
    unit: "0 off, 1 on",
    note: "Off: dial LAN addresses only from local discovery or your own list.",
    scale: 1,
    default: 0,
    min: 0,
    max: 1,
    group: Group::Safety,
};

/// Protocol violations, request floods and stalls before an address is
/// banned from the torrent; 0 never bans for them (PLAN-safety.md S6).
pub const BAN_VIOLATIONS: Tunable = Tunable {
    key: "net.ban_violations",
    label: "Misbehaviour before a ban",
    unit: "times, 0 never",
    note: "Broken messages, request floods, or requests never answered.",
    scale: 1,
    default: 3,
    min: 0,
    max: 20,
    group: Group::Safety,
};

/// How much of an IPv6 address a ban covers: one host usually holds a /64.
pub const BAN_IPV6_PREFIX: Tunable = Tunable {
    key: "net.ban_ipv6_prefix",
    label: "IPv6 ban covers",
    unit: "prefix bits",
    note: "64 bans the whole network one host is given; 128 one address.",
    scale: 1,
    default: 64,
    min: 48,
    max: 128,
    group: Group::Safety,
};

/// Whether the DHT routing table holds one node per address and few per
/// network in a bucket (PLAN-safety.md S3).
pub const DHT_RESTRICT_IPS: Tunable = Tunable {
    key: "dht.restrict_ips",
    label: "DHT nodes per network",
    unit: "0 any, 1 limited",
    note: "Limited: one node per address, one per /24 in each bucket.",
    scale: 1,
    default: 1,
    min: 0,
    max: 1,
    group: Group::Safety,
};

/// Whether DHT nodes whose id does not match their address are left out
/// of the routing table (BEP 42).
pub const DHT_ENFORCE_NODE_ID: Tunable = Tunable {
    key: "dht.enforce_node_id",
    label: "DHT secure node ids",
    unit: "0 prefer, 1 require",
    note: "Require drops nodes whose id is not tied to their address (BEP 42).",
    scale: 1,
    default: 0,
    min: 0,
    max: 1,
    group: Group::Safety,
};

/// Every tunable, in the order the dialog lists them.
pub const ALL: [Tunable; 17] = [
    BLOCK_POOL,
    PEER_BUFFERS,
    SEND_BUFFER,
    HALF_OPEN,
    UTP,
    BAN_STRIKES,
    BAN_BAD_PEERS,
    SYNC_SECONDS,
    SYNC_BYTES,
    CONNS_PER_IP,
    INBOUND_PER_IP,
    ACCEPTS_PER_MINUTE,
    LOCAL_PEERS,
    BAN_VIOLATIONS,
    BAN_IPV6_PREFIX,
    DHT_RESTRICT_IPS,
    DHT_ENFORCE_NODE_ID,
];

/// A value for each of [`ALL`], in its order, in stored units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tuning(pub [u64; ALL.len()]);

impl Default for Tuning {
    fn default() -> Self {
        Self(ALL.map(|t| t.default))
    }
}

impl Tuning {
    /// The value for `tunable`.
    pub fn get(&self, tunable: &Tunable) -> u64 {
        ALL.iter()
            .position(|t| t.key == tunable.key)
            .map_or(tunable.default, |i| self.0[i])
    }

    /// Set the value for `tunable`, held to its bounds.
    pub fn set(&mut self, tunable: &Tunable, value: u64) {
        if let Some(i) = ALL.iter().position(|t| t.key == tunable.key) {
            self.0[i] = tunable.clamp(value);
        }
    }

    /// How many differ from their defaults, for the Settings summary.
    pub fn changed(&self) -> usize {
        ALL.iter().zip(self.0).filter(|(t, v)| t.default != *v).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_is_in_bounds_and_shows_whole() {
        for t in ALL {
            assert!(t.min <= t.default && t.default <= t.max, "{}", t.key);
            assert_eq!(t.default % t.scale, 0, "{}", t.key);
            assert_eq!(t.min % t.scale, 0, "{}", t.key);
        }
    }

    #[test]
    fn keys_are_unique() {
        for (i, a) in ALL.iter().enumerate() {
            assert!(ALL[i + 1..].iter().all(|b| b.key != a.key), "{}", a.key);
        }
    }

    #[test]
    fn values_are_held_to_their_bounds() {
        let mut tuning = Tuning::default();
        assert_eq!(tuning.changed(), 0);
        tuning.set(&HALF_OPEN, 10_000);
        assert_eq!(tuning.get(&HALF_OPEN), HALF_OPEN.max);
        tuning.set(&SYNC_SECONDS, 0);
        assert_eq!(tuning.get(&SYNC_SECONDS), 1);
        assert_eq!(tuning.changed(), 2);
    }
}
