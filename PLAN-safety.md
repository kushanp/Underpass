# Safety against malicious peers

Goal: close the gaps left after banning (PLAN-banning.md). Every limit is a
tunable in Settings > Advanced (`underpass_core::tuning`).

| Step | What | Where |
| --- | --- | --- |
| S1 | IP blocklist plugin: eMule `.dat`, PeerGuardian `.p2p`, CIDR/IP lines, gzip, file or URL; sorted ranges, binary search; loaded off the engine thread | `crates/plugins/ip-filter` |
| S2 | Connections per address: per torrent (both directions) and across torrents (inbound); loopback exempt | `engine::guard`, `session.rs`, `listener.rs` |
| S3 | DHT: BEP 42 node ids (check, own id from the voted external IP, saved), one node per IP and per /24 (/64) per bucket, optional enforcement | `crates/dht` |
| S4 | Peer addresses from trackers, DHT, PEX and plugin sources: unroutable always dropped, local (private, loopback, link-local) only from LSD, saved or typed peers unless allowed | `core::netaddr`, `session.rs` |
| S5 | Incoming connection attempts per address per minute, TCP and µTP SYN, before any handshake work; blocklist checked there too | `engine::guard`, `listener.rs`, `udp.rs` |
| S6 | Bans for protocol violations, request floods and peers that never deliver; IPv6 bans by prefix | `reputation.rs`, `peer`, `session.rs` |
| S7 | Fuzzing: cargo-fuzz targets (nightly) plus seeded mutation tests on stable for the DHT, trackers, LSD, MSE, µTP and blocklist parsers | `fuzz/`, `crates/*/tests` |

## Tunables

| Key | Default | Bounds |
| --- | --- | --- |
| `net.conns_per_ip` | 2 | 1..=16 |
| `net.inbound_per_ip` | 8 | 1..=64 |
| `net.accepts_per_minute` | 30 | 1..=600 |
| `net.local_peers` | 0 (LSD and yours only) | 0..=1 |
| `net.ban_violations` | 3 | 0 (never)..=20 |
| `net.ban_ipv6_prefix` | 64 | 48..=128 |
| `dht.restrict_ips` | 1 | 0..=1 |
| `dht.enforce_node_id` | 0 | 0..=1 |

The Advanced dialog lays these out in a second column, "Safety".

## Status

S1 to S7 done on branch `peer-safety` (2026-12-22), not committed.
REQUIREMENTS.md: FR-65 to FR-70, AC-32 to AC-34.

Notes:

- The blocklist is the `ip-filter` plugin (default on, empty until a list
  is chosen in Plugin settings). The file picker now accepts several
  patterns separated by `;`.
- Peers from local discovery, the user, magnet `x.pe` and the client's own
  records are trusted (`Session::add_known_peer`); trackers, the DHT, PEX and
  other plugin sources use `add_discovered_peer`. `PeerSource::local()`
  marks LSD.
- Stall detection (`STALL_TIMEOUTS` = 3 timeouts, no block ever) and the
  request-flood threshold (`MAX_EXCESS_REQUESTS` = 2048, 4 forgiven per
  request taken) are constants; both feed `net.ban_violations`.
- BEP 42 replacement also applies when a full bucket cannot split, not only
  once the table is saturated. A moved node id is saved by the DHT plugin's
  `tick`. This client does not serve DHT queries, so it sends no `ip` key.
- The new mutation test found a real bug: a gzip body whose header ran
  into the trailer panicked `gunzip` (fixed in `tracker/src/http.rs`).
- `Command::ApplySettings` boxes its settings: `Tuning` grew past clippy's
  enum-size limit.
- Fuzzing: `fuzz/` (16 targets) needs nightly and cargo-fuzz, which are not
  installed here; the targets type-check on stable.
