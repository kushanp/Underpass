# Piece picking plan

Goal: every common piece-picking technique is implemented, each one is a
user setting, and a new algorithm can be added later without touching the
selector.

## Where it stands (before this plan)

`underpass-select` picks by the key
`(file tier, plugin rank, fresh, availability, piece index)`:
file priorities, a plugin `PiecePolicy` (the `sequential` plugin), finish
started pieces first, rarest first (estimated from a 10,000-sample ring),
lowest index on ties. Endgame lets a block go to 2 peers.

Missing: random first pieces, random tie-breaking, first/last piece of each
file, deadlines (streaming), speed classes, BEP 6 fast extension (suggest,
allowed fast, reject, have none), super-seeding (BEP 16), exact availability.

## Design

### One key, many contributors

The selector keeps one comparison key per candidate piece. Every technique
is a term in it, so they combine without special cases:

```
(deadline due, file tier, boost, strategy rank, fresh, availability, tie, piece)
```

- **deadline due**: a piece whose deadline is near goes first (K4).
- **file tier**: the user's file priorities (unchanged).
- **boost**: first/last piece of a file (K2), a peer's `suggest` (K5).
- **strategy rank**: the chosen piece order (below).
- **fresh**: a started piece beats a new one (unchanged).
- **availability**: rarest first; ignored while picking the random first
  pieces (K1).
- **tie**: a per-torrent random number when random tie-breaking is on,
  else 0 (K1).

### Strategies: the hook for your own algorithm

`underpass_select::strategy::PieceStrategy` is the trait an algorithm
implements. It is told the torrent's layout once (`prepare`) and ranks a
piece from what the selector knows about it (`rank`: index, availability,
whether started, how many blocks are left, have count). Lower is sooner;
ties fall to the later key terms, so a strategy only has to say what it
cares about.

Built in: **Rarest first** (rank 0 for all, so availability decides) and
**Sequential** (rank = window of N pieces from the start; N is a setting).
A plugin registers more through `Registrar::piece_strategy`, and each one
appears by name in the piece-order list. The old `PiecePolicy` still works:
it is wrapped as a strategy.

To add one later: write a type that implements `PieceStrategy`, register it
in `strategy::builtin()` (built-in) or from a plugin's `init` (plugin).

### Settings

Global defaults in **Settings > Piece picking…** (its own dialog: the
Settings page is already a screen tall), saved in the settings table under
`pick.*`, applied to running torrents at once:

| Setting | Default |
|---|---|
| Piece order (Rarest first, Sequential, plugin strategies) | Rarest first |
| Sequential window (pieces) | 8 |
| Random first pieces (0 = off) | 4 |
| Break ties at random | on |
| First and last piece of each file first | off |
| Exact availability counts | off (estimated, bounded memory, NFR-8) |
| Speed classes | off |
| Streaming read-ahead (pieces) | 16 |
| Fast extension (BEP 6) | on |

Per-torrent overrides from the torrent's context menu, **Piece picking ▸**:
order (default/rarest/sequential/plugins), first and last pieces, stream,
super-seeding. Saved per torrent (`pick.torrent.<id>`).

## Steps

| Step | Contents |
|---|---|
| K1 | Strategy trait and registry; key restructure; random first pieces; random ties; exact availability option; `PickerSettings` in core; settings save/load/apply; Piece picking dialog |
| K2 | First and last piece of each file (boost); per-torrent overrides (order, first/last) in the context menu |
| K3 | Speed classes: peers sorted into fast/medium/slow by download rate; a piece started by a class is continued by that class, so a slow peer cannot hold up a piece a fast one could finish |
| K4 | Deadlines: per-piece deadlines (RPC `set_piece_deadline`), streaming mode (rolling read-ahead from the first missing piece); a piece past half its deadline is asked of the fastest peers, duplicates allowed, past the open-piece cap |
| K5 | BEP 6 fast extension: advertise it; send have all / have none; reject instead of silently dropping; honour suggest (boost) and allowed fast (request while choked); grant an allowed-fast set |
| K6 | Super-seeding (BEP 16), per torrent, only while seeding: offer each peer one piece it lacks at a time, the next once another peer reports it |

## Status

**K1 done** (uncommitted, on top of the uncommitted Settings dialog work).

- `select/src/strategy.rs`: `PieceStrategy`, `StrategyFactory`, built-in
  `RarestFirst` and `Sequential`, `builtin()`, `find()`.
- `Selector`: `PickOptions` (random first, random ties, seed),
  `set_exact_availability`, `availability()`; key is
  `(tier, rank, fresh, availability, tie, piece)`.
- `TorrentEngine::set_picking`; `Registrar::piece_strategies` for plugins.
- Host `picking.rs`: `pick.*` settings, applied by revision each tick.
- UI: Settings > Downloads > Piece picking (summary + Change…), which opens
  `picking_dialog.rs`.
- The `sequential` plugin is unchanged. While it is on for a torrent its
  policy takes the place of the chosen order. It duplicates the built-in
  Sequential order and could be retired (the RPC plugin test uses it).
- Live: bbb with Sequential, window 1: 466 pieces, all within the first 476,
  unbroken from 0 to 287. With the defaults the pieces were scattered.
  The dialogs have not been checked on screen.

**K2 done** (uncommitted).

- `PickerSettings::first_last` (`pick.first_last`), the dialog checkbox, and
  the selector's boost field: `(tier, boost, rank, fresh, availability,
  tie, piece)`. `strategy::first_last_pieces` gives 1% of each wanted file
  at each end, at least one piece, as qBittorrent does.
- Per-torrent overrides: `TorrentPicking` (order, first/last), saved in
  `pick.torrents`, sent with `Command::SetTorrentPicking`, published as
  `ViewModel::picking_overrides`, and dropped when the torrent is removed.
  Torrent menu (Edit and right-click) > Piece picking: Default order, each
  order, First and last pieces first. Magnets (negative ids) are excluded
  until their metadata arrives, as with torrent priority.
- Live: bbb with first/last on and torrent 1 overridden to Sequential: the
  mp4's last 1% (pieces 1042-1053) and the poster arrived early, and the head
  arrived in order up to piece 148.
  The menu and dialog have not been checked on screen.

**K3 done** (uncommitted).

- `SpeedClass` (Slow, Medium, Fast) from how long a whole piece would take
  the peer alone: 5 s or less is fast, over 30 s (or not measured yet) is
  slow. The engine feeds each peer's smoothed rate in on every request pass
  (`Selector::set_peer_rate`).
- A piece remembers the class of the peer that started it (`piece_class`,
  dropped when it leaves `partial`). The "started" key field is now a
  stage: 0 own class's started piece, 1 fresh, 2 another class's piece, so
  a peer joins another class's piece only when nothing fresh is open to it
  (or the open-piece cap stops new ones).
- Setting `pick.speed_classes`, off by default; checkbox under Peers.
- Live, bbb, 60-75 s: speed classes on gave 507 and 560 pieces, off gave
  371. Open pieces ran a little higher with them on (about 50 against 39),
  within the buffer budget. One run with them on had 6 hash failures; the
  repeat and the control had none, so that was a bad peer.

**K4 done** (uncommitted).

- Deadlines are a pass before the key rather than its first field: a peer
  is first offered the piece with the earliest deadline it holds that has
  an unrequested block (past the open-piece cap). Then, if the peer is not
  slow, it is offered a block of an urgent piece (due within `URGENT`, 2 s,
  or late) that is on order from one other peer. The first copy to arrive
  cancels the other. Then the usual key.
- Deadlines come from `Selector::set_piece_deadline` (RPC
  `POST /rpc/deadline {"id","piece","ms"}`; no `ms` clears it) and from
  streaming. With streaming on, the `read_ahead` wanted pieces from the
  first missing one get deadlines 1 s, 2 s, ... away, refreshed on every
  request pass (`refresh_stream`).
- Settings `pick.stream` and `pick.read_ahead` (16); per-torrent
  `TorrentPicking::stream` (stored as a third field; old two-field lines
  still parse). Torrent menu > Piece picking > Stream; RPC
  `POST /rpc/stream {"id","on":true|false|"default"}`.
- Live: bbb with stream turned on over RPC and a 3 s deadline on piece 900:
  pieces 0-176 arrived in order and piece 900 arrived in 45 s; the rest
  were rarest first. The unknown torrent id got a 404.

**K5 done** (uncommitted).

- Wire: `SuggestPiece` (13), `HaveNone` (15), `RejectRequest` (16),
  `AllowedFast` (17). `allowed_fast_set` is BEP 6's canonical algorithm
  (k = 10) and matches its published example.
- Handshake fix: the listen port used to be written into reserved bytes
  6-7, which are flags (a port's low byte could switch on DHT or the fast
  extension, and peers read other clients' flags as ports). Reserved now
  holds flags only (`local_reserved`), and the port goes in the BEP 10
  handshake's `p`. A peer that connected to us is added to the known peers
  once its `p` arrives.
- Peer, when both sides offer it: open with have all / have none for a
  complete or empty client; a choked peer's request, one past the upload
  queue limit, and one for a piece we lack get a reject; a cancel is
  answered with a reject; choking a peer rejects its waiting requests
  except for its allowed-fast pieces. Being choked no longer drops our
  requests: a reject returns the block to the selector, a block sent
  anyway is kept, and the request timeout still catches a peer that does
  neither. While choked, a peer's allowed-fast pieces are requested
  (`Selector::next_request_in`, at most 32 kept per peer).
- A peer's suggestions (at most 16) lower that piece's boost for that
  peer only.
- We grant each IPv4 peer the pieces of its allowed-fast set that we hold
  when it connects.
- Setting `pick.fast_extension` (on by default; new connections only),
  checkbox under Peers in the piece picking dialog.
- Live, bbb, 75 s: real peers sent have all (13), allowed fast (5) and
  rejects (36), with no protocol drops, timeouts or hash failures; 436
  pieces from 10 peers. With it off: no fast messages, 537 pieces from 21
  peers (the swarm differed).

**K6 done** (uncommitted).

- Per torrent only: `TorrentPicking::super_seed` (a fourth stored field;
  older lines still parse) and `PickerSettings::super_seed`, which has no
  global key and is always off globally. Torrent menu > Piece picking >
  Super-seed; RPC `POST /rpc/superseed {"id","on":true|false}`.
- It applies while the torrent holds every piece, to peers that connect
  from then on: they are sent no bitfield (have none with the fast
  extension) and are shown pieces with `have`, two at a time, the least
  common first (counting pieces already on show to others), once their
  bitfield is in. A shown piece makes room for another when that peer or
  any other announces it (libtorrent's non-strict rule; the strict rule
  of BEP 16 stalls a lone leecher). A request for a piece the peer was
  not shown is not served (rejected with the fast extension).
- When it ends (turned off, or a piece fails a recheck), each such peer
  gets a `have` for every piece it was not shown.
- Loopback test: a super-seed and two leechers that trade with each other,
  8 pieces of 256 KiB. Both finish; the seed sends 1.46 copies of the data
  against 1.98 with it off.
- Live: the RPC endpoint answered 200, 404 for an unknown id and 400
  without `on`, and the override was stored. Super-seeding itself was not
  tried on the public swarm: it needs us to hold all of bbb and leechers
  that ask us, which its mostly-seeded swarm rarely has.

**The sequential plugin is retired** (2026-12-21, at the user's request).
Its crate and feature are gone. On the first start after the change,
torrents it ordered get the Sequential order as a per-torrent override,
once (`Picking::adopt_sequential_plugin`). `--enable-plugin sequential`
only logs a warning. A plugin's piece policy, if another plugin installs
one, still outranks the chosen order.

Each step: unit tests in `underpass-select` (or `peer`) for the technique,
an engine test where the engine wiring changed, and a live run on
`bbb.torrent` with a scratch `LOCALAPPDATA`.
