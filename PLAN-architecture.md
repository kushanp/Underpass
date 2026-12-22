# Plan: fix the architectural shortcomings

Source: the architecture review of 2026-12-21 (main at 39048b6). Nothing in the review was built or run, so step A0 measures before anything changes.

## What is being fixed

| # | Shortcoming | Steps |
|---|---|---|
| 1 | One engine thread does peer I/O, hashing, disk and database writes on a 250 ms poll (against `REQUIREMENTS.md` §6.1 and D-8). One peer can deliver at most 64 blocks a pass, about 4 MiB/s. | A1 to A4 |
| 2 | v2 and hybrid torrents are parsed against a wrong reading of BEP 52. Real ones are refused. | A5, A6 |
| 3 | No sparse files and no flush before a piece is recorded as held. | A1 |
| 4 | The host is one 6,800-line module with overlapping per-torrent flags and process-wide statics. | A2, A9 |
| 5 | The plugin API is three mechanisms, and the host knows plugin ids. | A7 |
| 6 | The snapshot channel is unbounded (it grows for the whole of a headless run), dialogs leave the window stale, and the host depends on the UI crate for its model types. | A0, A8 |
| 7 | `unsafe` is spread over 10 UI files; `window.rs` is 4,800 lines. | A10 |
| 8 | DHT, RPC, tracker and WireGuard-key weaknesses; path collisions; no CI or fuzz tests. | A0, A11 |

## Design

### The runtime (A1 to A4)

The engine thread keeps every decision and stops doing the slow work. The sans-IO cores (`TorrentEngine`, `Selector`, `PeerConnection`) do not change.

```
UI thread ── Command ─┐
RPC thread ─ RpcCall ─┤
net runtime ─ frames ─┼─▶ engine inbox ─▶ engine thread (decides) ─▶ snapshot slot ─▶ UI
disk worker ─ done ───┤         ▲
blocking pool ─ done ─┘         └─ recv_timeout(next deadline, at most 250 ms)
```

- **One inbox.** Today the loop polls seven channels and then sleeps (`run_loop.rs:401`). They become one `enum Event` on one channel, and the loop waits on it with a timeout. A command, a finished dial, or a block wakes the engine at once. The 250 ms deadline stays for the work that is timed: choking, request timeouts, rate samples, announces, the snapshot.
- **Disk worker.** One thread, `underpass-disk`. A finished piece is handed over with its hashes; the worker hashes it, writes it, and answers with `Verified`, `Rejected` or `DiskFault`. Until the answer the piece is *pending*: not requested again and not announced. Its buffer stays counted in `Pool::Blocks`, so a slow disk slows requests through the budget that already limits open pieces (`core.rs:1046-1049`). Re-verify and move keep their own one-at-a-time thread; they run for minutes and must not hold up writes.
- **Held on disk before held in the database.** The worker remembers which files it wrote. Every 5 s, or every 64 MiB, it calls `sync_data` on them and reports the pieces now durable. The engine records those in one transaction, replacing one autocommit per piece (`run_loop.rs:834`). Peers are told `have` as soon as the write succeeds. A clean exit drains the worker, syncs, records, then sets the clean flag; if that does not fit the 3 s exit (NFR-29) the flag stays unset and the next start re-verifies.
- **Sparse files.** A new file is marked sparse, so a first write near the end of a large file does not zero-fill everything before it. There is no preallocation: without `SetFileValidData`, which needs an administrator privilege, setting a file's length makes Windows zero-fill up to the first write, and writing zeros up front writes the data twice.
- **Free space.** Sparse files take space as pieces arrive, so the risk is a full disk halfway through. On add, and when the selection grows, the bytes still to be written are compared with the volume's free space, and the user is warned before anything downloads (FR-63). A write that fails for lack of space puts the torrent in `error` with "disk full".
- **Peer sockets on the net runtime.** The current-thread Tokio runtime already exists for dials (`engine/src/net.rs:56`). A connection becomes a task there: it reads, decrypts, splits frames, and sends them to the inbox in batches. It holds a byte credit (the 1 MiB it may buffer today); the engine gives credit back as it handles frames, so a busy engine slows the socket and not the heap. Outbound bytes go to a bounded per-connection queue; when it drains below the high-water mark the task says so, and the engine reads the next upload blocks then.
- **Refill on arrival.** When a block arrives the engine refills that peer's requests in the same turn, under the same rate-limit allowance, instead of on the next pass.

Why tasks on the existing runtime and not a readiness wait (`mio`) around the synchronous sockets: Tokio is already there and is what D-8 names; a second reactor would need its own socket types on Windows; and tasks move reads and RC4 off the engine thread as well.

Threads after the change: UI, engine, net runtime, 2 blocking pool, disk worker, RPC, one check or move at a time. Eight, against a limit of 16 (NFR-13).

### BEP 52 (A5, A6)

What the code assumes, and what BEP 52 says:

| | Code today | BEP 52 |
|---|---|---|
| `file tree` | top level (`torrent.rs:175`), leaves in a `files` list | inside `info`; nested dictionaries, a leaf is `{"": {length, pieces root}}` |
| `piece layers` | one string of 16-byte hashes (`torrent.rs:609`) | top-level dictionary, `pieces root` → concatenated 32-byte hashes |
| File offsets | contiguous | every file starts on a piece boundary |
| Merkle padding | odd nodes duplicated (`hash/src/lib.rs:142`) | padded with zero hashes |

`REQUIREMENTS.md` carries the same misreading (§1.4 "BEP 52 truncation", FR-29, D-4), so it is corrected with the code. Only the info hash is truncated (to 20 bytes), never a piece hash.

### Model crate and snapshots (A8)

- New crate `underpass-model`: `Command`, `ViewModel`, `Settings`, `Notice`, `RateTracker`, the input helpers. `core` goes back to parsing; `ui` and the host both depend on `model`; the host no longer imports from `ui` except to call `run`.
- The snapshot channel becomes a latest-value slot (`Mutex<Option<ViewModel>>`) plus a `PostMessage` to the main window. Nothing queues, and the window refreshes behind a modal dialog because the dialog's loop dispatches the message.
- `ui` stops depending on `rpc`: a new token is asked for with a `Command`, and the engine makes it.

### Plugin API (A7)

One model instead of three, and nothing plugin-specific left in the host:

- Tracker, peer source, port mapper and choker are built by the plugin with a `HostCtx`, instead of bare `fn` pointers (`plugin/src/lib.rs:181-184`).
- The network stack is an extension point in `Registrar`. The host installs it at one known place, before any socket, and `stack()` called before that is an error instead of silently choosing the OS stack (`net/src/lib.rs:118`).
- `Plugin::validate_setting` replaces the per-id checks in `host/plugins.rs:352-371`. `Plugin::conflicts()` replaces the hard-coded "WireGuard turns off LSD and UPnP" (`:111-120`).
- A plugin whose `init` fails is turned off with its reason shown (FR-50). Only a plugin that declares itself fail-closed (WireGuard) stops the start.
- The registry gains a *failed* state (the point above needs it) and a setting-changed hook.
- The enabled flags are read through `underpass-store`; the host drops its own `rusqlite` dependency.

## Steps

Each step is its own branch stacked on the previous one, off `main` (39048b6). Each is tested on its own. Commit and push only when asked.

### A0. Baseline, quick fixes, CI (`arch-baseline`)

- A loopback benchmark beside `engine/tests/two_session_transfer.rs`, `#[ignore]`d: one seed, one leecher, 1 GiB, printing MiB/s and the longest engine pass. Record the figure here. It is the check for A1 to A4.

  **Measured (2026-12-21, `engine/tests/loopback_benchmark.rs`, release, 250 ms passes, 1 MiB pieces):** 1 GiB in 907 s, **1.13 MiB/s**. Leecher: longest pass 988 ms, mean 2.7 ms. Seed: longest pass 182 ms, mean 1.2 ms. That is about 290 KiB a pass, well under the 64 blocks (1 MiB) a pass the review estimated. Not yet confirmed, but the likely bound is the seed: an uploading connection stops queueing at `SEND_HIGH_WATER` (64 KiB, `session.rs:31`) and its socket is written only from the pass. A3's outbound queue, where a connection reports room, is meant to remove this.
- Headless: drop the snapshot receiver, so a `--no-ui` run stops queueing four snapshots a second (`host/mod.rs:352-396`). Record private bytes over a 10-minute soak, before and after.

  **Measured (2026-12-21, release, `--no-ui`, `bbb.torrent` held at 1 KiB/s):** private bytes after 0/5/10 minutes were 1.7/11.9/20.2 MiB before (about 1.8 MiB a minute, without end) and 1.7/4.4/4.7 MiB after. The engine now gets no snapshot sender in a headless run, so it builds no snapshots at all.
- `same_subnet` compares the last octet for 172.16/12 (`host/mod.rs:650`). Use the on-link prefix length of the interface `GetBestRoute2` chose.
- RPC token: `getrandom`, and no token if it fails (`rpc/src/auth.rs:36-39`). This drops `rpc`'s `windows` dependency.
- GitHub Actions on `windows-latest`: `cargo build --release`, `cargo test --workspace`. No `cargo fmt` check; the crates are not rustfmt-clean.

**Test:** unit tests for the subnet check (10/8, 172.16/12, 192.168/16, public) and the token failure path.

### A1. Disk worker (`disk-worker`)

- `underpass-disk`: `DiskWorker`, the pending state, sparse files, periodic `sync_data`, the durable report.
- The free-space check on add and on a selection change, and "disk full" as an error reason (FR-63).
- `TorrentEngine::route_block` hands a whole piece over instead of calling `verify` and `commit` (`core.rs:947`, `:972`); a new `on_piece_result` applies the answer.
- `Store::mark_pieces_present` (one transaction); a schema guard that refuses a database newer than this build.
- Shutdown order as in the design.

**Done (2026-12-21).** Measured with the same benchmark, the leecher on the worker: 1 GiB at 1.28 MiB/s (was 1.13); leecher's longest pass 10.6 ms (was 988 ms), mean 1.8 ms. Throughput is still bound by the 250 ms pass, which A2 and A3 remove. Live: `bbb.torrent` downloaded in 110 s, exit took 614 ms, and the next start restored 1055/1055 pieces without a re-verify. Notes: the worker is installed process-wide (`DiskWorker::install_global`) and an engine made without one, as in tests, hashes and writes inline; marking files sparse and reading free space are Win32 calls with no safe std equivalent, so `underpass-disk` has a `sys` module that NFR-45 now lists; removing a torrent now closes its session (and settles the disk) before its data is deleted.

**Test:** engine tests with a worker that answers late, answers `Rejected`, and answers `DiskFault`; a pending piece is never requested twice. A kill between write and record leaves the piece unrecorded and the next start downloads or re-verifies it. A 50 GiB sparse file takes its first write at the end in under a second. A torrent larger than the free space is warned about before it starts; a write that fails with `ERROR_DISK_FULL` puts it in `error` with "disk full". Benchmark: longest engine pass.

### A2. Engine inbox (`engine-inbox`)

- `enum Event` and one channel; `recv_timeout` replaces `network_wait`'s sleep.
- An `Engine` struct owns what are now `run_loop`'s arguments and locals (torrents, store, discovery, plugins, publisher, listener, magnet id counter), so `handle_command` stops taking seven parameters.
- The embedded WireGuard stack is pumped by a task on the net runtime, not from the engine's wait (`run_loop.rs:398-411`).

**Test:** a command is acted on within 10 ms while idle (headless `pause`, timed). All existing engine and host tests pass. WireGuard loopback test (`wireguard-test.ps1`) still passes.

**Done (2026-12-21).** Commands and RPC calls are `Event`s on one inbox; the window and stdin send through `CommandSender` (in `underpass-core`), which wraps each command for it. Work that finishes elsewhere (dials and inbound handshakes on the net runtime, disk answers, fetched `.torrent` files, announces, checks and moves) keeps its own channel and sends one coalesced `Wake` after it. A wake serves the sessions at once, at most every 5 ms, so a burst is served together; the timed pass stays at 250 ms. The `Engine` struct owns what were `run_loop`'s arguments and locals, and `Publisher` owns its snapshot sender, so it has no lifetime. The embedded VPN stack is pumped every 2 ms by a task on the net runtime, started after plugin init: asking for the stack before the WireGuard plugin installs one fixes the default stack. Measured: an RPC `pause`/`start` round trip while idle takes 6.2 ms median, 7.3 ms worst (`tests/command_latency.rs`); the same test on A1 took 214 ms. The loopback benchmark drives sessions directly and is unchanged until A3 puts peer sockets on the inbox. Live: `bbb.torrent` downloaded in 70 s, exit took 1.5 s, the next start restored 1055/1055 pieces. WireGuard: the steps of `wireguard-test.ps1` run headless in a scratch `LOCALAPPDATA` with the debug build: handshake with the loopback peer, "VPN transport ready" 0.25 s after start, exit 23 ms. The 180 s kill-switch wait was not re-run. Exit behaviour is unchanged: as before, the engine stops on an exit command or on a failed snapshot send, not when the command senders drop.

### A3. Reactive peers (`reactive-peers`)

- Connection tasks, byte credit, outbound queue, refill on arrival, as in the design. TCP and the embedded tunnel's virtual streams.
- `Session` keeps a synchronous `tick` that drains its own events, so the engine tests keep their shape.
- Upload reads go through the disk worker, started when a connection reports room.
- Revisit `MAX_REQUEST_DEPTH` (`peer/src/lib.rs:154`) against the benchmark.

**Test:** the benchmark, target at least 10× the A0 figure on loopback. A peer that stops reading is dropped at the same 1 MiB as today. A flooding peer cannot grow the inbox past its credit. Budget figures (`Pool::PeerBuffers`) match before and after with 50 peers. Live: `bbb.torrent` in a scratch `LOCALAPPDATA`.

**Done (2026-12-21).** A TCP connection, plain or a tunnel stream, is a `PeerLink` (`engine/src/link.rs`): a reader task that reads, decrypts, frames and decodes, and a writer task that encrypts and writes; both wake the engine. Dials and inbound handshakes on the runtime hand over a link; the paths that handshake on the calling thread keep `TcpTransport` and call `into_link`. The reader holds at most its credit, which starts at 20 KiB (one block and its framing, inside the 32 KiB baseline), doubles while the reader keeps running into it, up to one maximum message, and drops back after 2 s without; the reservation covers the credit and the send queue and shrinks back once the queue drains. The send high-water mark is 256 KiB, and the writer wakes the engine when the queue falls below 128 KiB. Upload blocks are read on the disk worker (`ReadJob`, answered `Block`), started when the connection has room; the worker wakes the engine once its queue is empty or after 1 ms of work rather than per block. µTP stays on the engine thread until A4. At the user's request (2026-12-21), values an advanced user may tune are now settings: `underpass-core::tuning` lists each with its key, unit, default and bounds, and Options > Settings > Advanced edits them, applied at once. The block pool and peer buffer ceilings (saved before, but with no dialog), the send buffer per peer (256 KiB), connection attempts per torrent (16), and the disk sync interval and size (5 s, 64 MiB). The engine and disk worker take their defaults from the table; a saved value out of bounds is held to them with a warning. Each later step adds its own tunables there. `MAX_REQUEST_DEPTH` is unchanged: the benchmark's passes average under 0.1 ms and it is bound by the one disk worker hashing, writing and reading for both sides. Measured, 1 GiB on loopback with passes woken as the host's are: 168 to 176 MiB/s with the seed's reads on the worker, 265 MiB/s with them inline, against 1.13 (A0), over 140×; on fixed 250 ms passes it is still 1.7 MiB/s, so the gain is the waking. Tests: a peer that stops reading is dropped at the 1 MiB cap; a flooding peer is held to the credit (20 KiB until the session reads); 50 peers reserve exactly 50 × 32 KiB of `Pool::PeerBuffers`, as before; messages cross a tunnel stream, plain and encrypted. Live: `bbb.torrent` complete within 80 s, exit 0.5 s, 1055/1055 restored. The super-seed test's figure moved: the seed now answers a request as it arrives, before an endgame cancel can stop it, so on its 2 MiB torrent the seed sends 1.5× to 1.8× (was a steady 1.46×; 2.0× to 2.1× without super-seeding). Its check is now "under a copy per leecher, and the leechers trade at least a quarter of the data", which both separate cleanly.

### A4. Timed network work off the tick (`net-drivers`)

- uTP: one shared UDP socket and task; retransmit and ack timers from the connection's own deadline, not 4 Hz. This also allows inbound uTP.
- UPnP discovery and its HTTP exchanges move to the blocking pool (`nat_driver.rs:237`, `:459`).
- The DHT driver's socket becomes an inbox source.

**Test:** the uTP loopback test with 2% loss reaches the TCP figure within a factor of 2. No engine pass over 50 ms in a 10-minute live run (`TickLaps`).

**Done (2026-12-21).** The µTP connection was rewritten (`wire/src/utp_conn.rs`), at the user's choice, because it had never worked against another client: it overwrote the receive side's `ack_nr` with the peer's ack of our packets, so it never acked data or a FIN, and it had only been tested against itself. It now follows BEP 29 as libutp does: directional connection ids; the acceptor's random sequence number, which the initiator takes from the SYN's answer; a receive-side `ack_nr` that only data and FIN advance; an ack every four packets and at the end of each batch read, with a selective ack while packets are held out of order; `timestamp_difference` as our clock minus the peer's timestamp; resends of every hole a selective ack reports three packets past, or of the oldest after three duplicate acks, with the window halved once per loss; and on a timeout, the oldest resent, the window down to one packet and the timeout doubled, three in a row ending the connection. `next_deadline` says when it next has timed work.

`engine/src/udp.rs` holds the listen port's UDP socket, shared by µTP and the DHT, on the net runtime. Whichever of the DHT and the peer listener wants the port first binds it. A task reads every datagram waiting, sorts each by its first byte (µTP's type and version, or bencode's `d`), and then answers each connection it touched once. DHT datagrams are queued for the DHT driver and wake the engine. Each µTP connection has a timer task that sleeps to its own deadline. To the code above, a connection is a `UtpStream` with `read` and `write_all`, so the encryption handshake, the BitTorrent handshake and `PeerLink` are the ones TCP uses. An inbound SYN starts a connection whose opening goes through the listener's routing, as an inbound TCP peer's does. Dials go over TCP first and over µTP after a failed dial, and so on alternately. The old tick-driven `UtpTransport` is gone. The socket asks for 4 MiB buffers each way: Windows' default of 64 KiB held under fifty packets, and a quarter of a burst was lost before it was read. The tunnel stack keeps µTP off and the DHT on its own socket. A new advanced value, Peer protocol (`net.utp`), chooses TCP only, both (the default), or µTP only.

NAT-PMP and UPnP now map the port over UDP as well as TCP (best effort; the TCP mapping drives the state machine), and UPnP discovery and its HTTP calls run on the blocking pool. The DHT fallback socket, LSD and NAT-PMP sockets are non-blocking: their 1 ms read timeouts each waited a whole Windows timer tick, about 15 ms, on every pass. `TickLaps` now logs the longest pass of the run at exit, with its phases, and the exit logs the connections opened over each transport.

Measured, 8 MiB over loopback in a release build (`udp::tests`): µTP 0.32 s, about 26 MB/s; with 2% of datagrams dropped each way, 0.39 s and no timeouts; TCP 12 ms. So 2% loss costs µTP about 20%, but µTP on loopback is some 30 times slower than the kernel's TCP: it is a user-space protocol with a packet per 1,400 bytes, an ack every four, and a lock and a wake per datagram. The plan's factor of 2 is not met on loopback. Internet peers rarely send faster than a few MB/s, where this costs little, and the live runs below are the real check. Live, `bbb.torrent` in a scratch profile: with µTP only, complete in 191 s from real peers, every one of the 76 connections µTP; with the default (TCP first), complete in 60 s, and of 441 connections 5 came over µTP after a TCP dial failed. Longest engine pass over the 10-minute default run: 34.5 ms (nat 16.5, discovery 15.2) before the sockets were made non-blocking. After, two more 10-minute runs: one had a single 50.8 ms pass in the peer phase, which did not recur; the next, with persistence timed apart and every pass over 50 ms logged, had none, longest 5.4 ms of 2,303 passes. `TickLaps` now reports any pass over 50 ms. Tests: the connection's handshake, acks, selective acks, loss and timeout recovery, FIN from both sides, reset, a repeated SYN, bounded send queue, window and sequence wrap; loopback transfers with and without loss; the µTP/DHT sorting.

### A5. BEP 52 parsing (`bep52-parse`)

- Parse `file tree` and `piece layers` as specified; zero-hash Merkle padding; BEP 47 pad files (not created on disk).
- A hybrid torrent downloads as v1. Its v2 half is checked for shape only.
- A v2-only torrent, and a magnet with only `xt=urn:btmh:`, is refused with "v2-only torrents are not supported yet" (FR-3, FR-2). A hybrid magnet resolves through its `btih`.
- Correct `REQUIREMENTS.md` §1.4, FR-29 and D-4 (the misreading of BEP 52). Scope was settled on 2026-12-21: hybrids in 1.0, v2-only after it (§1.3).
- Fixtures: a real v2 and a real hybrid `.torrent` (libtorrent publishes a pair of BEP 52 test files), plus the three already in the repo root.

**Test:** the corpus tests against the real fixtures; the hybrid fixture's v1 info hash matches the published one.

**Done (2026-12-21).** `parse_torrent` reads `file tree` inside `info` and `piece layers` as a top-level dictionary. A hybrid's v2 half is checked for shape: its tree lists the v1 files other than pad files, in order, with the same paths and lengths; each file with data starts on a piece; every layer is one 32-byte hash per piece and hashes up to its `pieces root` with zero-hash padding. The piece length must be a power of two. Metadata from peers has no `piece layers` and is checked without them. In a hybrid, BEP 47 pad files are left out of `Torrent::files`: they are not shown or created, and the piece store reads the gaps they leave as zeros. A v1-only torrent keeps its pad files, because saved file priorities are indexed by its full list. A v2-only `.torrent` fails with `TorrentError::V2Only` and a `btmh`-only magnet with `MagnetError::V2Only`, both "v2-only torrents are not supported yet"; a `btmh` other than sha2-256 (`1220`) is refused. A saved v2-only magnet is dropped at startup with a warning; it could never have finished.

The 16-byte "v2 piece hashes" are gone from the parser, the engine, the disk worker, re-verify and the host. `underpass-hash` has BEP 52's tree instead (`block_hashes`, `merkle_root` with zero-hash padding, `pad_hash`, `root_from_layer`, `piece_layer_hash`, `file_root`), ready for A6. `verify_piece` checks the v1 hash only. The store's `v2_piece_hashes` column stays in schema 2 and is written empty. `PieceResult::Verified::unreconcilable` and `Compat::HybridUnreconcilable` stay for A6, which is the only thing that can detect an unreconcilable hybrid; for now the flag is always false.

Fixtures: libtorrent's `bittorrent-v2-test.torrent` and `bittorrent-v2-hybrid-test.torrent` in `crates/core/tests/fixtures`. The hybrid's info hashes match its published magnet (`631a31dd…`, `d8dd32ac…`), and all eight of its piece layers hash up to their roots. A generated hybrid covers pad files, a single file, metadata without layers, mismatched halves, a corrupted layer, a missing layer and a non-power-of-two piece length. A disk test shows that a pad gap is never created and reads back as zeros. 1017 tests pass. Live: a release headless run refused the v2 fixture with the message, downloaded bbb in 55 s, and restored 1055/1055 pieces after a restart.

### A6. v2-only torrents (`bep52-v2`), after 1.0

Not part of 1.0 (decided 2026-12-21; `REQUIREMENTS.md` §1.3). Kept here so the design is not lost.

- Per-file piece ranges in `Geometry`; 32-byte layers in the store (schema 3); Merkle verification per piece.
- v2 handshake (truncated SHA-256, reserved bit), announces with the truncated hash, both swarms for a hybrid.
- `hash request` / `hashes` / `hash reject`, which a v2 magnet needs because `piece layers` is outside `info`.

This is the largest step and may split in two (download from a `.torrent`; then magnets).

**Test:** the v2 fixture downloads from a local v2 seed and re-verifies; FR-3's unreconcilable hybrid is refused.

**Started 2026-12-21, on the user's request ("work on A6").** Split in two:

*A6a, v2-only from a `.torrent`.*
- *Layout.* A v2-only torrent is laid out the way a hybrid already is once its pad files are dropped: each file starts on a piece boundary, and the gap after it is zeros nobody stores or sends. Global piece numbers run across the files in `file tree` order, as BEP 52 has them. `Geometry` learns that a piece ends at its file's end (`aligned`), and the selector takes per-piece sizes, so the short last piece of each file is asked for at its real size.
- *Identity.* A v2-only torrent's `info_hash` is its truncated SHA-256 (BEP 52: the hash used in the handshake, with trackers and in the DHT), and `info_hash_v2` holds the same. Every path keyed by `info_hash` (handshake, MSE, listener, trackers, DHT, LSD, the store, the host's registry) then works unchanged. A hybrid keeps its SHA-1 there.
- *Hashes.* `underpass-hash` gets `V2Piece { root, whole_file, length }`: a piece-layer hash for a file longer than a piece, or the file's `pieces root` for a file of one piece. `check_piece(data, v1, v2)` returns Valid, Invalid or Unreconcilable (v1 matches, v2 does not). `Torrent::v2_piece_hashes` holds one per piece for a v2-only torrent and for a hybrid whose `piece layers` came with it; a hybrid without them (from a magnet) checks v1 only, as now. The engine, the disk worker, `reverify` and the move job carry them next to the v1 hashes.
- *Wire.* The handshake sets BEP 52's v2 bit (reserved byte 7, 0x10) for a torrent with a v2 half.
- *Store.* Nothing new: a restored torrent is parsed again from its saved `.torrent` bytes, which hold the layers. Schema 3 waits for A6b.
- *Requirements.* §1.2, §1.3, FR-3, FR-29, AC-9 move v2-only from a file into scope; a `btmh`-only magnet is still refused until A6b.

**A6a done (2026-12-21), uncommitted on `bep52-v2`.**
- *Parser.* `parse_torrent` accepts a v2-only torrent. Its files come from `file tree`, each followed by a pad entry to the next piece so `place_files` lays it out as a hybrid without pads. `info_hash` is the truncated SHA-256. `Torrent::v2_piece_hashes` holds a `V2Piece` per piece, for v2-only torrents and for hybrids with layers. A v2-only torrent without layers is refused with `V2WithoutLayers` (it can only come from peers, A6b). `Torrent::piece_size` ends a v2 piece with its file. `TorrentError::V2Only` is gone; `MagnetError::V2Only` stays and now says to add the `.torrent` file.
- *Hashes.* `underpass-hash` has `V2Piece`, `PieceHashes` (v1 and v2 lists behind `Arc`) and `check_piece`, which returns `Unreconcilable` when v1 matches and v2 does not. `PieceJob` carries `v2`; the worker writes an unreconcilable piece and reports it. `reverify` and the move job take `PieceHashes`.
- *Layout.* `Geometry::aligned()` ends each piece with its file; the host's `geometry_of` uses it for v2-only. The selector takes `with_short_pieces`, built by the engine from an aligned geometry.
- *Engine and wire.* `TorrentEngine::with_v2_hashes`, `hashes()` and `local_reserved` (BEP 52's bit 0x10 in reserved byte 7 when there are v2 hashes); the session's handshake uses it. The host passes v2 hashes on add, restore, metadata and rebuild.
- *FR-3.* A hybrid flagged unreconcilable is stopped by the run loop with the reason shown, as a disk fault is.
- *Not in A6a.* Hybrids still join only their v1 swarm; `Announcer::set_v2_hash` is still unused.
- *Checks.* 1068 workspace tests pass, clippy is clean. New tests cover the v2 layout and hashes, libtorrent's published v2 torrent (11 files, 371 pieces, `caf1e1c3…`), a single-file v2 torrent, a missing layer, both halves of a hybrid, aligned geometry, v2 re-check, short pieces in the selector, the v2 handshake bit and the store round trip. They also cover a v2-only download between two real sessions over loopback, which fails if the aligned layout is removed, and an unreconcilable hybrid piece. Live (bbb, the only torrent live tests may use): downloaded in 60 s, restored as seeding. No v2 torrent was run live.

*A6b, v2 magnets and both swarms.* Layers fetched with `hash request` / `hashes` / `hash reject` (ids 21-23); a `btmh`-only magnet accepted; a hybrid announced and served under both hashes.
- *Wire.* Messages 21-23, each a 48-byte header (`pieces root`, base layer, index, length, proof layers); `hashes` carries the hashes, then the uncle hashes for the proof.
- *Serving.* An engine with v2 hashes answers a request for a file's piece layer: the hashes asked for, padded past the layer's end, and the uncles up to the root when asked. Any other request, or one for a file it lacks, gets `hash reject`.
- *Fetching.* `LayerExchange` in the engine, beside `MetadataExchange`: once a v2-only magnet's metadata is in, it asks peers that set the v2 bit for each file's piece layer in chunks of at most 512 hashes. It accepts a file's layer only when the whole layer hashes to the file's `pieces root`, and asks another peer if it does not.
- *Store, revised:* no schema 3. The verified layers go into the saved metadata as a `piece layers` key, appended after `info` the way `preserve_magnet_trackers` adds trackers before it, so the info bytes and the info hash are untouched. The saved torrent is then an ordinary v2 `.torrent`, and restore is A6a's.
- *Magnet.* `btmh`-only is accepted; its swarm hash is the truncated SHA-256.
- *Both swarms.* Moved to A6c: a hybrid is announced (trackers, DHT, LSD) and routed (listener, MSE) under its v2 hash as well.

**A6b done (2026-12-21).** `underpass-wire` has `hash request`, `hashes` and `hash reject` (21-23) with a 48-byte `HashSpan`; the peer machine records the v2 bit and passes the three messages up as `Event::Hash`. `underpass-hash::LayerTree` pads a piece layer to a power of two and answers a span with its hashes and the uncles BEP 52 asks for (the first log2(length)-1 proof layers are implied). The engine builds a tree per file longer than a piece in `with_v2_hashes` and answers every request: `hashes` for a span of one of its files' piece layers, `hash reject` otherwise. `hashes` and `hash reject` from peers queue for `take_hash_reply`. `MetadataExchange` reports v2 metadata as `NeedsLayers` (the wrapped info, its v2 hash, the piece length and each file's root and piece count, from `torrent::needed_layers`) instead of dropping it as malformed. `LayerExchange` asks one v2 peer per file for its whole layer in spans of up to 512 with no proof, keeps nothing until the whole layer hashes to the root, and on a reject, a wrong layer or 30 s of silence leaves that peer out for the file and asks another; a peer that leaves hands its file back unblamed. `torrent::with_piece_layers` adds the layers as the last top-level key, so the saved bytes are an ordinary v2 `.torrent` and restore is A6a's. `parse_magnet` joins a `btmh`-only link under its truncated hash; `MagnetError::V2Only` is gone, and a saved v2 magnet is restored rather than dropped. The host keeps the pending layers in the magnet's stage and runs them in `resolve_magnet_metadata`, then takes the normal resolved path.
- *Checks.* 1075 workspace tests pass, clippy is clean. New tests cover the hash messages (round trip and mutation), a layer tree's answers and proofs, a layer fetched in spans, a wrong layer and its peer left out, a reject, a timeout and a peer leaving, the layers put back into metadata from peers (and a wrong one refused by the parser), and a `btmh`-only magnet between two real sessions over loopback: metadata, then both files' layers from the seed's trees, then the download, with every file matching.

*A6c, both swarms.* A hybrid announced and routed under its v2 hash as well.

**A6c done (2026-12-21).** The host's `TorrentHandle::v2_swarm` is a hybrid's truncated v2 hash (none for v1 or v2-only), and `PluginHost::install` gives it to the session and to the tracker source. *Trackers:* `Announcer::set_v2_hash` no longer adds an `info_hash_v2` URL parameter, which BEP 52 does not define and UDP trackers never saw; each announce that the tracker answered is repeated under the v2 hash for its peers only (the schedule follows the torrent's own hash), and a stop goes out under both. `TrackerSource::set_v2_hash` passes it through, with a default that does nothing. *DHT and LSD:* `Discovery` lists both hashes as swarms, so the plugins announce and look up each unchanged, and a peer found under the v2 hash is added with `add_known_v2_peer`; leaving stops both. *Listener and MSE:* `Session::set_v2_swarm` registers the second hash for encrypted peers and `serves` routes a handshake naming either; the reply names the hash the peer named, and the peer machine (`also_accept`) takes it and keeps it for the connection. *Dialling:* a hybrid tries each swarm's hash over TCP and µTP in turn (`failures / 2`), starting with the swarm the peer was found in.
- *Checks.* 1077 workspace tests pass, clippy is clean. New tests: a hybrid seeder taking a peer that names only the v2 hash and dialling one under it, over loopback (fails without `set_v2_swarm`); a hybrid announcing and stopping under both hashes at a loopback tracker, and a v2-only one announcing once; a hybrid magnet in both discovery swarms, a peer from either reaching it, and leaving both on removal. Live (bbb, v1): downloaded in 50 s, restored as seeding. No hybrid was run live.

### A7. Plugin API (`plugin-api`)

As in the design. Compiled-in plugins are ported one by one; behaviour does not change except that a failed optional plugin no longer stops the start.

**Test:** `--plugins` output unchanged. A missing on-complete program starts the client with the plugin off and a notice. A WireGuard configuration error still stops all traffic. A build with every plugin feature off compiles and runs.

**Done (2026-12-21).** The four factories in `Registrar` (tracker, peer source, port mapper, choker) are shared closures (`Arc<dyn Fn …>`) the plugin builds in `init`, so they can capture what it read there. `Registrar::net_stack` carries a plugin's network stack. The host installs it, or the system's, at one place in `host::run`, right after the plugins start and before any torrent socket. `underpass_net::stack()` called before that answers with the system stack for that call only, instead of fixing it, and `used_before_install()` puts a warning in the log; the live runs have none. WireGuard registers its tunnel, its adapter binding, or a blocked stack after a configuration error, and no longer calls `install` itself. `Plugin` gains `validate_setting` (on-complete, folder-rules and WireGuard check their own values; the host's per-id `match` is gone), `setting_changed`, `conflicts` (WireGuard names LSD and UPnP; the host's hard-coded rule is gone) and `fail_closed` (WireGuard). The registry records a failed plugin's reason (`failure`). A failed `init` turns the plugin off with a notice unless it fails closed, which stops the start as before. The host reads the enabled flags through `Store::plugin_switches`, read-only, and no longer depends on `rusqlite`. Tests: the registry turns a failed plugin off and names it, stops on a fail-closed one, takes conflicts only from enabled plugins, and routes setting checks and changes to the owner; an early `stack()` does not fix the system's stack. 1019 tests pass. Live (release, scratch profiles, `bbb.torrent`): `--plugins` prints the same 8 lines; `--enable-plugin wireguard` turns LSD and UPnP off as before. `--on-complete-program` naming a missing file starts with the plugin off and "The On completion plugin could not start … choose an executable file" in the log, and downloads 276 MB in 45 s (before, the start stopped). `--wireguard-conf` naming a missing file reports "WireGuard could not start" and connects no peer. `--no-default-features` builds with no warnings, and its `--plugins` lists none. Not from A7: `--plugins > file` panics with "failed printing to stdout" in this build and in the 2026.12.19 dist build; a pipe works.

### A8. Model crate and snapshots (`model-boundary`)

As in the design.

**Test:** with the add dialog open, the list behind it keeps updating. A headless build's dependency tree shows `ui` only through `run`. `cargo tree -p underpass-ui` has no `rpc`.

**Done (2026-12-21).** `underpass-model` (`crates/model`) holds `Command`, `CommandSender`, `Settings`, `ThemeChoice`, the preview types, the view model (`view`, formerly `ui::model`) and the input helpers (`input`, with `expand_magnet`). It forbids `unsafe` and knows no Win32. `core` keeps the types the engine and store share (`TorrentPriority`, `FilePriority`, `EncryptionMode`, now in `core::options`), the tuning table and the picker settings. The host imports from `underpass-ui` only `run`, `forward_to_running` and `show_startup_error`, the three entry points that open a window. The Downloads-folder lookup the host also needed moved to `underpass-disk`'s `sys` module (NFR-45 now lists it). Snapshots go through `model::snapshot`: a latest-value slot the engine replaces, which posts `WM_SNAPSHOT` when it goes from empty to full. The window takes the newest on that message, so a modal dialog's loop delivers it. Every dialog copies what it reads from the model before its loop, so replacing the model under it is safe. Behind a dialog the notices and the download-folder check wait until the window is enabled again. Dropping the window's end closes the slot, which stops the engine as the closed channel did. `ui` no longer depends on `rpc`: the settings dialog sends `Command::NewRpcToken` with a `Reply` and waits up to 5 s for the engine's answer. Tests: the slot keeps only the newest, wakes the window once per take, and reports a closed window; 1014 tests pass. Live (release, scratch profile, `bbb.torrent`): with Settings open and the main window disabled, the list behind it went from 3.1% at 1.2 MB/s to 33.3% at 10.4 MB/s in 10 s; New token in the dialog shows a token the engine made. `cargo tree -p underpass-ui` has no `underpass-rpc`.

### A9. Host structure (`host-structure`)

- Real modules with their own imports instead of `use super::*`.
- `TorrentHandle`'s `state`, `paused`, `done`, `checking`, `metadata`, `magnet_row` and `preview` become one state enum; `present` and the hash tables are read from the engine instead of copied (`torrent.rs:40-43`).
- Encryption mode, fast extension, listen port and limits move from statics into the `Engine`'s configuration. The log and the network stack stay global.

**Test:** unit tests for every state transition (add, metadata, check, pause, error, complete, move), which is the coverage the host lacks today (33 tests).

**Done (2026-12-21).**
- *Modules.* Every host module names its imports. The ten `use super::*` and the `use x::*` of each module in `host/mod.rs` are gone; only test modules keep `use super::*`. Each name comes from the module that defines it (`super::commands::handle_command`, not through `mod.rs`).
- *State.* `TorrentHandle` has `stage: Stage` (`Preview { preview, exchange }`, `Magnet { exchange, row }`, `Checking`, `Ready`) and `run: Run` (`Running`, `Paused`, `Stopped`, `Failed`) in place of `metadata`, `magnet_row`, `preview`, `checking`, `paused` and the stored `state`. `state()` derives what is shown and saved from those and the engine, so it cannot disagree with them. A check no longer carries `then_paused`: a start or pause during it changes `run`, and the check ending only sets the stage back to `Ready`. A check or move of a torrent stopped by an error or its ratio ends paused, as before. `done` stays a field: it marks the completion as recorded (the completed announce, the plugins' `Completed`), an event the derived state cannot carry. A completion is now recorded for any ready torrent not yet done, where before only one in `Downloading`.
- *Engine-owned data.* The hash table and the stored-piece map are read from the engine (`v1_hashes()`, an `Arc` the check thread shares; `stored()`, kept by the engine as pieces become durable) instead of copied into the handle.
- *Statics.* The encryption mode, the fast extension, the listening port and the global limits are an `underpass_engine::Config` the host creates at start and shares with every session (`Session::share`) and the listener (`SessionListener::share`). The engine's `set_encryption_mode`, `set_fast_extension` and the host's `LISTEN_PORT` and `global_limits()` are gone. The listener passes the mode to an inbound peer's exchange, so a change reaches the next peer. The engine's encryption tests now each have their own `Config` and no longer take turns. Left global, as planned: the log, the network stack; also the inbound info-hash registry, the tuning values and the µTP mode.
- *Tests.* Ten transition tests in `host::torrent::transitions`, against a two-piece torrent on disk and the real `handle_command`: the derived state, add started or paused, pause and start, a magnet resolving and one resolving to a torrent already added, a check that drops a spoilt piece and keeps a pause made during it, a check of a failed torrent, a disk failure and restart, completion recorded once, and a move. Each was run five times in a row without a failure. 1030 tests pass; clippy is clean.
- *Live* (release, scratch profile, `bbb.torrent`): the download completed in 55 s; on the next start the torrent restored with 1055/1055 pieces and its saved state is `seeding`; longest engine pass 3.5 ms.

### A10. UI internals (`ui-structure`)

- `unsafe_op_in_unsafe_fn` denied in `underpass-ui`; every block gets its `// SAFETY:` line.
- `#![forbid(unsafe_code)]` in every crate except `underpass-ui` and `underpass`, whose blocks NFR-45 lists (amended 2026-12-21). `underpass-budget`'s `unsafe impl Send`/`Sync` go: every field is atomic, so the type is `Send` and `Sync` already.
- `window.rs` split along its seams: message loop, `wnd_proc`, layout, tray, menus, add flow, painting, formatters.
- One `Dialog` helper for class registration, the modal loop and page state, with the state behind a `RefCell` so a re-entrant borrow is caught instead of aliased (`settings_dialog.rs:420`).
- The folder picker lists directories off the UI thread (`picker.rs:320`).

**Test:** existing UI tests; a manual pass over every dialog in both themes. AC-26's grep finds `unsafe` only in `underpass-ui` and the listed host blocks.

**Done (2026-12-21).**
- *Lints.* `underpass-ui` denies `unsafe_op_in_unsafe_fn`. Every other library and plugin crate forbids `unsafe_code`; `underpass-disk` denies it and allows it only in its `sys` module, and the `underpass` binary keeps the blocks NFR-45 lists. `underpass-budget`'s `unsafe impl Send`/`Sync` are gone: a compile-time check asserts `Budget` is both. The interface-change callback in the host is a safe `extern "system" fn`. NFR-45's list names the adapter lookup with the other IP Helper calls.
- *Safe functions* (the user's choice: no blanket blocks). Of the UI's 174 `unsafe fn`, the ones whose caller has nothing to uphold became plain functions, with their Win32 calls in a few blocks, each with a `// SAFETY:` line saying what that block relies on. What stays `unsafe` documents its precondition under `# Safety`: the window and subclass procedures, functions that turn an `LPARAM` or a drop or copy-data handle into a pointer, the add dialog's functions given its `*mut State`, the list views' display-info fillers, and `theme::message_box`, which takes raw strings.
- *Main window state.* It stays a pointer, because the window re-enters itself synchronously (`SetWindowPos` sends `WM_SIZE`, menus and message boxes run their own loops) and a `RefCell` would drop those messages. The pointer is now an `St` newtype that only `state_of` makes, and `state_of` checks the window's class first, so a function given an `St` needs nothing from its caller. The places that held a reference into the state across a call that re-enters the window were fixed: the settings dialog now gets a cloned command sender, the tray tooltip is cloned before `Shell_NotifyIconW`, and the VPN tooltip asks `WindowFromPoint` before it borrows the tooltip.
- *Modules.* `window.rs` (4,834 lines) is `window/` with eight modules, each naming its imports: `proc` (the window procedure and input), `layout`, `commands`, `tray`, `menus`, `open` (the add flow and failure notices), `paint` and `format`; `mod.rs` keeps the state, `run` and the message loop.
- *Dialogs.* `dialog::Modal` registers the class, creates the window with its page in a `RefCell`, runs the modal loop and focuses the first control once shown. Each dialog reaches its page through a `with_page` that checks the window's class and borrows the cell, so a re-entrant message is logged and skipped instead of given a second `&mut`. The settings, advanced, piece-picking and plugin dialogs, the folder picker and the text prompt use it; the prompt's static and three thread-locals are gone. `save` and `change_advanced`/`change_picking`, which held `&mut Page` across a message box or a nested dialog, now borrow only for each step. The add dialog keeps its own pointer: its list view sends it notifications while it refreshes rows. Its state is now read and written only through that one pointer.
- *Picker.* A folder is listed on a worker thread, which posts a registered message when it is done; the newest listing wins, and the drives at the top are still read directly.
- *Also fixed:* the clipboard read is bounded by the block's size, not only by a terminating NUL.
- *Checks.* 1030 tests pass; clippy is clean; a grep of the source finds `unsafe` only in `underpass-ui`, the host's listed blocks and disk's `sys`, each block with a SAFETY line. Live (release, scratch profile, `bbb.torrent`): the window, Settings with its piece-picking, advanced and folder-picker dialogs nested inside it, plugin settings and the magnet prompt each opened, kept the window disabled while open and closed back to it; the picker listed its folder from the worker; the log shows no panic and no skipped message. The pass over every dialog in both themes by eye is left to the user.

### A11. Hardening (`hardening`)

- DHT: a response must match a pending query's transaction id *and* address; random transaction ids; nodes are added only from such responses (`dht/src/client.rs:344-371`). The node id is random per install, not derived from the port (`routing.rs:414`).
- RPC: check `Host` and the token from the request head before reading the body; one deadline for the whole request.
- Tracker: no redirect from HTTPS to HTTP, none to loopback or LAN from a public tracker.
- WireGuard `.conf` protected with DPAPI before it goes into `plugin_setting`.
- Torrent files that collapse to one path (duplicates, case-only differences, a file where a directory is needed) are refused at parse; `disk` rejects `..` itself.
- A mutation test over the real `.torrent` fixtures and over wire frames: a seeded loop of byte flips, truncations and length edits, asserting no panic.

**Test:** unit tests per item, each written to fail first.

**Done (2026-12-21).**
- *DHT.* Each pending query remembers the address it went to. A response or error counts only when its transaction id and its source both match one; anything else is counted as `unmatched_dropped` and adds no node, not even the responder. Transaction ids are random (getrandom, never one already pending), not a counter. The node id is random, made once per install by the DHT plugin and kept in its plugin settings as `node-id`; `DhtConfig::node_id` passes it to the driver, and `Dht::new()` makes a fresh one when there is none.
- *RPC.* The head is read and checked first: `Host`, the token, and a `Content-Length` that must be a number within the cap. Only then is the body read, so a client without the token makes the server read nothing past the head. A repeated `Host`, token or length header is refused as malformed. One deadline (`READ_TIMEOUT`, 5 s) covers the whole request: each read waits only for what is left of it, so a client sending a byte at a time is cut off.
- *Tracker.* A redirect may not leave HTTPS. If the first request reached a public address, no hop may connect to a loopback, private (RFC 1918, IPv6 unique-local), link-local, CGNAT, unspecified or multicast address; the check is on the resolved address, so a public name that resolves inward is refused too. A tracker on the LAN may still redirect within it.
- *WireGuard.* The plugin API gained `HostCtx::secret` and `set_secret`; the host seals with DPAPI (`CryptProtectData`, current user) in `host/secret.rs`, marked by a `sealed:dpapi:` prefix. The WireGuard plugin keeps the `conf` text that way. A value an older version saved in the clear still reads, and is sealed on the next start.
- *Paths.* `parse_torrent` refuses a file list in which two files land on one path once sanitised (repeats, case-only differences, a file where another needs a folder) with `TorrentError::PathCollision`; BEP 47 pad files are left out. `PieceStore::new` and each file open accept only plain name components, since `Path::starts_with` passes `root\..\x`.
- *Mutation tests.* `core/tests/mutation.rs` mutates the BEP 52 fixtures and `bbb.torrent` (when present) and a magnet link; `wire/tests/mutation.rs` mutates every peer message, the handshake, ut_metadata, PEX and a µTP packet with a SACK. Each is a seeded xorshift loop of flips, overwrites, truncations, inserted and removed spans and edited length fields. It found one panic: `parse_magnet` split a `btmh` value at byte 4, inside a character; fixed, with its own test.
- *Checks.* 1055 workspace tests pass, clippy is clean. Live: bbb downloaded in 70 s on a scratch profile over TCP with the DHT finding peers, restored as seeding, and the DHT node id was saved once.

## Order

1. **A0 to A3** first. They are the runtime, and everything else is easier to judge once the engine is not the bottleneck.
2. **A5** next: small, and a correctness bug.
3. **A4**: the rest of the runtime work.
4. **A8, A7, A9, A10, A11** in that order. A7 changes neither speed nor memory, so it does not go early.
5. **A6** after 1.0.

Not planned here: the picker's cost per request and the estimated availability ring were flagged in the review from reading only. A0's benchmark will show whether they matter; if they do, they get their own step.

Also not planned here: external plugins. This plan covers the compiled-in plugins only (D-15) and makes no provision for loaded modules.

## Decisions (2026-12-21)

The three open questions, settled, with `REQUIREMENTS.md` amended to match:

1. **v2-only torrents move out of 1.0.** Almost every published BEP 52 torrent is a hybrid, and after A5 a hybrid downloads through its v1 half. A6 is the largest and riskiest step, for torrents that are rare. Until then a v2-only torrent or `btmh`-only magnet is refused with a clear message. Amended: §1.2, §1.3, FR-2, FR-3, AC-9, AC-10.
2. **NFR-45 is amended, with no `sys` crate.** A wrapper crate would move every Win32 call without making it safer. Instead `unsafe` is allowed in `underpass-ui` and in listed blocks of the `underpass` crate; every other crate forbids it, so the compiler checks the boundary. Amended: NFR-45 (now MUST), D-13, §6.3, §6.5, AC-26. Done in A10.
3. **Sparse files, no preallocation, and a free-space check.** True preallocation needs an administrator privilege, and zero-filling writes the data twice. The real cost of sparse files, a full disk halfway through, is covered by checking free space on add. Preallocation can be a setting later if asked for. Amended: A-4, new FR-63. Done in A1.

## Status

| Step | Branch | Commit |
|---|---|---|
| A0 | `arch-baseline` | de43ca2 |
| A1 | `disk-worker` | dd5e0a4 |
| A2 | `engine-inbox` | 68b8c6c |
| A3 | `reactive-peers` | d2fe484 |
| A4 | `net-drivers` | f4a8aac |
| A5 | `bep52-parse` | 292c536 |
| A6 | `bep52-v2` | A6a 8f3699a, A6b 3214996, A6c ff6678e |
| A7 | `plugin-api` | a8c3eee |
| A8 | `model-boundary` | 45592a6 |
| A9 | `host-structure` | b008ff7 |
| A10 | `ui-structure` | 666f7d4 |
| A11 | `hardening` | 0a35238 |
