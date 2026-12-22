# Banning peers that send bad data

Goal: a peer that sends data failing its hash is found and banned, so one
malicious or broken peer cannot keep a download from finishing. An honest
peer that shared a bad piece with it is not banned for that.

## Where it stands

- A block is fed to `TorrentEngine::route_block(piece, begin, data)` with no
  record of who sent it (`core.rs`, `Event::BlockReceived`). In endgame a
  later copy of a block overwrites the earlier one in the `PieceAssembler`.
- The disk worker hashes the whole piece. A failure comes back later, through
  `poll_disk`, as `PieceResult::Rejected { piece }`. The engine counts
  `pieces_rejected`, drops the piece and asks for it again. Nothing else
  happens, so a peer that always sends garbage is asked again forever.
- By the time the verdict arrives the sender may have disconnected, so blame
  cannot be looked up from live connections. It has to be recorded when each
  block arrives.
- The session already refuses addresses through `accepts(addr)`, built from
  plugin peer filters. It is used by `add_known_peer` and the dialler, and by
  `admit_handshaken` only when a filter exists
  (`!self.filters.is_empty() && …`).

## Design

### Who sent each block

The session tells the engine each connection's IP when it opens it. While a
piece is assembled, the engine keeps the sender's IP for every block: the
last one written, because that is the copy in the buffer. The record moves
with the piece to `pending` and is dropped when the verdict is handled. Its
size is one address per block of each piece in flight, so the block pool
already bounds it.

Bans are by IP, not IP and port: a peer that reconnects gets a new port and a
new `PeerId`. IPv4-mapped IPv6 addresses are normalised to IPv4 first.

### Deciding (smart ban)

When a piece fails:

- **One sender for every block:** that IP sent the bad data. Ban it.
- **Several senders:** each gets a strike for this piece, and the piece
  becomes a *suspect*. The worker returns the SHA-1 of each 16 KiB block of
  the bad data along with the rejection (it already has the buffer). The
  engine keeps `(ip, block hash)` per block of the suspect piece.

When a suspect piece later passes, its job asks the worker for the good
block hashes too. Every IP whose block differed from the good one is banned:
that is proof. Every IP whose blocks all matched loses that piece's strike.

An IP is banned when its strikes reach a threshold (an advanced setting,
default 3). This catches an attacker in a piece that never passes, or one
whose suspect record was dropped for space. Strikes are never cleared by
passed pieces generally: an attacker could mix good pieces with bad.

Suspect records are capped (default 64 pieces per torrent). The oldest is
dropped first, and its strikes stay. For a 4 MiB piece the record is 256 ×
(16 + 20) bytes, about 9 KiB, so the cap is under 1 MiB.

Not blamed:
- A hybrid piece that matches its v1 hash but not its v2 tree. That is the
  torrent's fault (FR-3), and it arrives as `Verified { unreconcilable }`,
  not `Rejected`.
- Disk faults, malformed blocks (already dropped as protocol noise), and
  pieces that fail a recheck of data already on disk, which no peer sent.

### Enforcing

The engine queues each new ban, and the session takes it on its tick:

- Every connection from that IP is closed, with a new `Disconnect::Banned`
  reason so the log says why.
- The IP joins the session's ban set, which `accepts` checks first. That one
  check stops dialling and keeps peers from trackers, the DHT, LSD and PEX
  out of the known list. Addresses already in the known list are removed.
- `admit_handshaken` checks `accepts` always, so a banned peer that dials in
  is refused before our handshake is sent.

**Scope:** per torrent, for the life of the session (until the torrent is
removed or the client exits); not persisted. A host behind a shared address
(CGNAT, a university) is not shut out of every torrent for one bad user,
and an attacker loses access to the swarm it attacked.

### Visibility and settings

- Counter `peers_banned` beside `pieces_rejected`. The torrent's details
  show both, and one log line per ban gives the torrent, the reason (sole
  sender, proved by a passed piece, or strikes) and the address, redacted
  as peer addresses already are.
- Advanced settings (`core::tuning`):
  - `net.ban_strikes`: failed shared pieces before a ban, default 3,
    range 1–20.
  - `net.ban_bad_peers`: on or off, default on. Off still counts strikes
    and logs, but bans nobody, for diagnosing a torrent whose data
    disagrees with its hashes.

## Steps

One branch per step, stacked as before. Each ends with the workspace tests
passing, clippy clean, and the live bbb check.

### B1. Blame record (`ban-blame`)

- `TorrentEngine::set_peer_ip(peer, ip)`, called by the session when it
  opens a connection (`open`). `route_block` takes the sender's `PeerId` and
  records its IP per block; the record follows the piece to `pending`.
- `on_piece_result` hands the record of a `Rejected` piece to a
  `Reputation` type (new module `engine/src/reputation.rs`), which for now
  only counts strikes.
- **Tests:** a piece from one peer, and one from two peers in endgame (last
  writer recorded); the record survives the sender disconnecting before the
  verdict; nothing is kept after a verified piece.

### B2. Sole-sender bans and enforcement (`ban-enforce`)

- `Reputation` bans a sole sender at once, and any IP at the strike
  threshold. `TorrentEngine::take_bans()` returns them.
- The session closes the IP's connections (`Disconnect::Banned`), adds it to
  its ban set, prunes the known list, and checks `accepts` in
  `admit_handshaken` unconditionally.
- The tunables `net.ban_strikes` and `net.ban_bad_peers`.
- **Tests:** over loopback, a seeder that corrupts one block of every piece
  is banned after its first piece, is disconnected, is not redialled, and
  is refused when it dials in; the leecher completes from an honest second
  seeder. With `ban_bad_peers` off it is counted, not banned.

### B3. Smart ban (`ban-smart`)

- `PieceResult::Rejected` gains the bad piece's block hashes, computed only
  when more than one IP sent its blocks. `PieceJob` gains a flag asking for
  the good block hashes, set when the piece is a suspect, and `Verified`
  carries them.
- `Reputation` keeps the capped suspect records, bans the IPs whose block
  differed, and clears the strikes of those that matched.
- **Tests:** a unit test of `Reputation` for each outcome (proved, cleared,
  strikes, cap); over loopback, an honest seeder and a seeder that corrupts
  one block per piece, with pieces shared between them: the corrupter is
  banned once a piece passes, the honest one never is, and the download
  completes.

### B4. Visibility (`ban-report`)

- `peers_banned` in the engine counters and the torrent details, beside
  rejected pieces; the log line per ban.
- REQUIREMENTS: a new FR for banning, NFR-23 amended (a bad piece is asked
  again *and* its sender is found), and an acceptance test (the B3 loopback
  case).

## Done (2026-12-21)

B1-B4 were built together on branch `peer-banning`.

- **Engine.** `reputation.rs` holds strikes, suspect records (capped at 64)
  and bans; its two settings are process-wide atomics, like the other
  tunables. `TorrentEngine` keeps a blame record per piece (`blame`), fed by
  `route_block_from(peer, ..)`. `route_block` stays for blocks with no
  sender and blames nobody. `set_peer_ip`, `take_bans`, `is_banned`,
  `peer_ip` and the `peers_banned` counter are new. A piece asks the worker
  for block hashes only when it has several senders or is a suspect.
- **Disk.** `PieceJob::block_hashes`; `Verified` and `Rejected` carry
  `block_hashes`; `PieceAssembler::block_hashes()`.
- **Session.** It gives each connection's address to the engine in
  `open`. After servicing connections it polls the disk, and `apply_bans`
  closes banned addresses' connections and prunes the known list, the v2
  list and dial history. `accepts` checks the ban first, and
  `admit_handshaken` now always checks `accepts`.
- **Host.** One WARN line per ban for the torrent, and one for the peer
  (address redacted at INFO and above). `banned` joins the status log
  line, and the Peers column and tooltip read "3/8, 1 banned".
  `net.ban_strikes` and `net.ban_bad_peers` are in the Advanced dialog.
  `current_tuning` now reads the µTP mode back too (`udp::mode()`); before,
  the dialog always showed its default.
- **Changed from the design.** No `Disconnect::Banned`: the session drops
  connections with a reason string in `SessionReport::dropped`, so a ban
  uses that ("banned: it sent data that failed its hash") and also reports
  `SessionReport::banned`. There is no separate details page to show the
  counts on, so they are in the Peers column instead.
- **Requirements.** New FR-64 and AC-31; NFR-23 amended.
- **Checks.** 1085 workspace tests pass, clippy is clean. New tests:
  `Reputation` unit tests (sole sender, unknown sender, proved and cleared,
  strikes, the cap, IPv4-mapped addresses), and `engine/tests/peer_banning.rs`.
  That file covers engine-level sole-sender and smart bans and nobody blamed
  without a sender. It also has a loopback test: a corrupt seeder is banned,
  cut off, not redialled, not re-added, and refused inbound, and an honest
  seeder at 127.0.0.2 then completes the download. That test fails without
  `apply_bans`, and the inbound assertion fails with the old filter-only
  check. One `nat_driver_tests` case failed once under full-suite load and
  passed five runs alone; it is unrelated timing.

## Later, not in this plan

- **v2 exact blame.** A v2 or hybrid piece with a piece layer can ask peers
  for its 16 KiB leaf hashes with a proof up to the trusted piece hash
  (BEP 52 hash request, base layer 0), and find the bad block without
  waiting for a passing copy. Most v2 peers answer only the piece layer, so
  it is an addition to smart ban, not a replacement.
- **Parole.** After a failed piece, give its retry to one peer alone so
  blame is exact even without block hashes. This needs a picker change, and
  smart ban already covers the case.
- **A persistent or client-wide ban list,** and a "Ban peer" command in the
  peer list.
