# Requirements Specification — Underpass

A BitTorrent client for Windows that keeps a modest memory footprint, written in Rust.

| Field | Value |
| --- | --- |
| Product name | Underpass |
| Document type | Requirements specification (normative) |
| Version | 0.3 (draft for review) |
| Date | 2026-10-04 |
| Target platform | Windows 11 x64 (Windows 10 22H2 x64 supported with reduced guarantees) |
| Target toolchain | Rust stable 1.98 (MSVC toolchain) |

---

## 1. Purpose and scope

### 1.1 Purpose

Underpass is a desktop BitTorrent client for Windows that keeps a modest memory footprint.
It downloads and uploads torrent content to peers, verifies downloaded data, and presents a
single-window user interface. It stores session state in a single SQLite database file so that a
full restore needs no sidecar index. Dependency choice is left open: any crate from crates.io may
be used, and implementation effort takes priority over a minimal memory profile.

### 1.2 In scope

- Downloading and uploading via BitTorrent v1 over TCP and uTP, including hybrid v1/v2 torrents (BEP 52), which download through their v1 half and are checked against both halves when their piece layers came with them, and v2-only torrents, added from a `.torrent` file or from a `btmh`-only magnet whose piece layers are fetched from peers with BEP 52's hash messages. A hybrid is in both its v1 and its v2 swarm.
- DHT, PEX, LSD (local service discovery), UPnP/NAT-PMP port mapping, and trackers.
- Resumption across restarts using a single SQLite database.
- Content verification (chunk and whole-file hashes).
- A minimal single-window Windows GUI: torrent list, per-torrent actions, and a status bar.
- A small local HTTP RPC interface for scripting, health checks, and remote add.
- Optional bandwidth shaping and a seeding-ratio limit.

### 1.3 Out of scope

| Excluded | Rationale |
| --- | --- |
| Magnet-link metadata over sources other than UDP/HTTP trackers and DHT | v1 magnet resolution depends on peers; UDP/HTTP trackers and DHT cover the intended case |
| Peer discovery over the µTP extension protocol (BEP 29) | Adds a second stack for marginal benefit on modern connections |
 | Web UI, browser UI, and torrent-creation UI | The interface surface is one local window plus a minimal RPC endpoint |
| Terse (bencode) `.torrent` file creation or editing | Client role only |
| DHT v6 (RFC 4380 mainline DHT) | DHT v1 covers the intended use case |
| UPnP IGD v2 rich-device profiles | NAT-PMP and UPnP IGD v1 cover port mapping |
| UDP hole punching / NAT traversal (e.g. BEP 41/44) | Peer addresses are learned from trackers and DHT |
| Bandwidth-scheduler-based super-seeding | Rarest-first and endgame selection only |
| Cross-platform builds (macOS, Linux) | The first release targets Windows x64 |

### 1.4 Definitions

| Term | Meaning |
| --- | --- |
| **Piece** | The fixed-size unit of a torrent's content that is hashed and transferred |
| **Piece length** | Size of one piece, fixed for the life of a torrent (torrent protocol) |
| **v1 hash** | SHA-1 piece hash list (BEP 3) |
| **v2 hash** | The root of a file's SHA-256 Merkle tree over 16 KiB blocks (`pieces root`, BEP 52). The tree is padded to a power of two with zero hashes. A file longer than one piece also has a piece layer: one 32-byte hash per piece, in the top-level `piece layers` |
| **Hybrid torrent** | One `info` dictionary carrying both the v1 file list and `pieces` and the v2 `meta version` 2 and `file tree`, each file starting on a piece boundary behind a BEP 47 pad file |
| **BEP 47 pad file** | A v1 file entry with `attr` containing `p`: zeros that line the next file up with a piece. A hybrid's pad files are not shown or created on disk; their bytes read as zeros |
| **info hash** | SHA-1 of the bencoded torrent `info` dictionary (v1 identifier) |
| **truncated info hash** | SHA-256 of the bencoded `info` dictionary, first 20 bytes (v2 identifier) |
| **utp** | µTP, a BitTorrent transport layered over UDP (BEP 29) |
| **DHT** | Mainline distributed hash table, v1 in this product |
| **PEX** | Peer extension, protocol `ut_pex` (BEP 11) |
| **LSD** | Local service discovery, `0000http://…/` multicast announce |
| **Reservoir window** | Recent sample of piece/peer history used to score which pieces are rarest |
| **Scrape** | Tracker request asking for a torrent's current seed/peer/download counts |
| **Working set** | Memory the process holds that is not reclaimable by the allocator or OS |
| **Floor** | The smallest number that satisfies a requirement; it is a pass/fail threshold, not a target |

### 1.5 Priority labels

| Label | Meaning |
| --- | --- |
| **MUST** | Required in the 1.0 release. Absence blocks release. |
| **SHOULD** | Expected in the 1.0 release. A documented reason is needed to defer it past 1.0. |
| **MAY** | Optional. Implementing it needs no justification. |
| **TARGET** | A goal the implementation aims at. Release-blocking only where the acceptance test says so. |
| **FLOOR** | The hard minimum for a stated property to hold. Release-blocking. |

---

## 2. Product description and user scenarios

### 2.1 Product description

Underpass is a single-window torrent client. The window shows a list of torrents with their
name, state, progress, download and upload rates, and reason. A right-side action panel starts,
pauses, removes, re-verifies, and sets per-torrent limits. A status bar shows global rates, peer
counts, and listening ports. A local RPC endpoint lets scripts add torrents by path or magnet link
and read status.

### 2.2 User stories

**US-1 — Add and start a torrent**
As a user, I select "Add torrent" in the window, choose a `.torrent` file, and the client adds it
and begins downloading. The row shows the name and rising progress within 2 seconds.

**US-2 — Add by magnet link**
As a user, I paste a magnet link into the add box. The client shows the torrent in "metadata"
state, resolves metadata from peers, and then downloads.

**US-3 — Monitor progress**
As a user, I read the progress percentage, rates, peers, and ETA for every torrent from the list
and status bar without opening a detail view.

**US-4 — Control a torrent**
As a user, I start, pause, resume, and remove torrents from the action panel. Removing a torrent
asks whether to keep the downloaded data.

**US-5 — Verify on demand**
As a user, I run "Re-verify" on a torrent after a suspected crash or a manual change to the files,
and the client reports how many pieces are missing before repairing them.

**US-6 — Leave running safely**
As a user, I close the window and choose "Minimize to tray", or "Exit". After a restart, every
torrent is restored with its state, progress, and files intact.

**US-7 — Set limits**
As a user, I set global and per-torrent download and upload limits, plus a seeding-ratio limit, and
I see the effective limits in the window.

**US-8 — Script and monitor**
As a user, I query a local HTTP endpoint to list torrents, add a torrent, and check liveness, from
a script or a monitoring agent.

**US-9 — Set the download location**
As a user, I choose the download directory for each torrent. A torrent that arrives without a
chosen location uses the configured default and is reported in the log.

**US-10 — Inspect failures**
As a user, I read the per-torrent status reason ("tracker unreachable", "no seeds", "disk
error") and the log file to understand why a torrent is not progressing.

### 2.3 Assumptions

| ID | Assumption |
| --- | --- |
| A-1 | The user has at least one reachable peer source: a tracker, DHT peers, or LAN peers. |
| A-2 | The Windows filesystem is NTFS or ReFS. FAT32 and exFAT are used with a warning about the 4 GiB file size limit. |
| A-3 | The machine has outbound TCP and UDP. Blocked UDP degrades DHT, uTP, and LSD but leaves HTTP/HTTPS tracker and TCP peer traffic working. |
| A-4 | The user accepts that downloading uses the disk. Data files are created sparse (FR-63), so space is taken as pieces arrive rather than up front. |
| A-5 | A single user account runs the process. No per-user ACL isolation is promised beyond the file paths the user chooses. |
| A-6 | The process is a normal user process, not a Windows service. Autostart is a user-level registry/startup-folder entry. |

---

## 3. Technical constraints

These constraints shape the rest of the document. Everything in section 4 is designed to satisfy
them.

| ID | Constraint |
| --- | --- |
| C-1 | Platform is Windows x64. A portable build (no installer) and a signed installer are both produced. |
| C-2 | The UI is a single native window. No web view, no embedded browser, no HTML/CSS renderer. |
| C-3 | Rust 1.98 stable, MSVC toolchain, no nightly features. C and C++ dependencies are allowed where a mature library is the cheaper or safer path. |
| C-4 | Release binary is a static Rust core plus Win32 calls through the `windows` crate bindings. Native and C/C++ dependencies are allowed, and they are pinned through `Cargo.lock` so builds stay reproducible (NFR-43). |
| C-5 | Session state persists in one SQLite database file. No separate piece-index files, no second metadata store. |
| C-6 | The process runs as a normal user process with no elevated privileges. |
| C-7 | Outbound network is TCP and UDP; inbound requires explicit user permission per torrent category, or explicit user opt-in for listening ports. |
| C-8 | Default installation exposes no listening TCP port. A single local HTTP RPC port is opt-in and bound to loopback. |
| C-9 | Test and usage data collection is off by default and, when enabled, restricted to counters listed in section 5.4. |

### 3.1 Stack decision

The native window is built directly on Win32 through the `windows` crate bindings. The single
WebView2 dependency that most Windows Rust GUIs introduce is excluded by constraint C-2, because
WebView2 costs roughly 60–120 MB of private bytes in the renderer and utility processes as soon as
it renders its first page.

The rest of the dependency space is open. Any crate from crates.io may be used, including crates
that wrap C or C++ libraries or that run a build script, and the hand-rolled components listed below
are defaults rather than mandates. Choosing an existing library over an in-tree implementation is
the expected default whenever the library is maintained, safe to audit, and a reasonable fit.
Where a hand-rolled component is kept for footprint or protocol reasons, the reason is recorded in
§6.4.

| Layer | Default choice | Reason |
| --- | --- | --- |
| Language and toolchain | Rust 1.98 stable, MSVC | Constraint C-3 |
| UI | Direct Win32: owner-drawn list view, `WM_PAINT` double buffer, `CreateWindowExW` | Minimal visual surface, no web runtime, one process (C-2) |
| Async runtime | Single-threaded `tokio` current-thread runtime, 2 worker threads total | No `LocalSet` juggling, low idle footprint |
| Persistence | `rusqlite` with the bundled SQLite (WAL mode) | One file, mature, `mmap` friendly (C-5) |
| Hashing | `sha1`/`sha2` (RustCrypto) with runtime-detected SHA-NI and AVX2 | Hashes pieces and the info dictionary |
| Peer wire | `tokio-util` length-delimited framing; hand-rolled handshake and message codecs, or a crate that covers them | The protocol is small either way; a library is preferred when it fits |
| Compression | `brotli` and `deflate` for tracker responses | Trackers serve both |
| Peer discovery | `mainline` DHT v1, `ut_pex`, LSD | §1.3 exclusions |
| Transports | TCP, µTP over UDP | TCP first; µTP inbound, and outbound after a failed TCP dial (see FR-16) |
| Port mapping | NAT-PMP and UPnP IGD v1, in-tree or from a crate | Small and single-purpose; either source is acceptable |
| Hash table keys | SHA-1 of the peer ID with the last four bytes replaced by random | Universal-local-port rule |

### 3.2 Rejected alternatives

| Alternative | Reason for rejection |
| --- | --- |
| WebView2/Egui/iced/WinUI (C#-adjacent) hosting | Renderer process footprint conflicts with the memory goal; C-2 |
| Tauri (WebView2 + Rust) | Same renderer cost as above |
| `slint` | Renderer-free, and admissible under the relaxed dependency policy, but a declarative UI engine is more machinery than one list needs |
| GTK/Qt on Windows | Large C/C++ runtime, larger RSS for a minimal window |
| Multi-threaded Tokio runtime or async-std | The network and disk work fit two threads (FR-6) and thread stacks dominate idle footprint |
| `libtorrent`/`rtorrent` FFI | A C++ runtime and shared allocator defeat the footprint goal |
| SQLite with a separate piece map and resume file | Second state store to keep consistent (C-5) |

---

## 4. Functional requirements

### 4.1 Torrent management (TM)

| ID | Requirement | Priority |
| --- | --- | --- |
| FR-1 | The client MUST accept a `.torrent` file, parse it per BEP 3 and BEP 52, and report the parser outcome for a malformed or unsupported file. | MUST |
| FR-2 | The client MUST accept a `magnet:` URI (BEP 9) and add a torrent whose metadata is unresolved. A hybrid magnet carrying both `xt=urn:btih:` and `xt=urn:btmh:1220…` MUST be accepted and resolved through its v1 hash; a magnet with only `btmh` is v2-only and MUST be joined under its truncated SHA-256 hash. Its metadata (BEP 9) has no piece layers, so each file longer than one piece MUST have its layer fetched from peers that set the v2 bit with `hash request` (BEP 52), and a layer MUST be accepted only when it hashes to the file's `pieces root`; a peer whose layer does not is not asked for that file again. The client MUST answer every hash request for a piece layer it holds with `hashes`, and any other with `hash reject`. The torrent is saved with the fetched layers as an ordinary v2 `.torrent`. | MUST |
| FR-3 | The client MUST distinguish torrent compatibility classes: v1-only, v2-only, hybrid (both hashes present and reconcilable), and hybrid-unreconcilable (both present but v1 piece hashes do not match the v2 Merkle tree). It MUST refuse hybrid-unreconcilable torrents with a clear message: a hybrid whose piece layers came with it is checked against both halves, and is stopped with that message the first time a piece matches its v1 hash but not its v2 tree. It MUST download a v2-only `.torrent` (BEP 52): every file starts on a piece, each file's last piece is short, every piece is checked against its piece-layer hash or, for a file of one piece or less, its `pieces root`, and the swarm is joined under the truncated SHA-256 info hash with the v2 bit set in the handshake. It downloads a hybrid through its v1 half, and MUST join both of a hybrid's swarms: it is announced to each tracker, the DHT and LSD under its SHA-1 and its truncated SHA-256 hash, takes peers (plain or encrypted) that name either, answers each in the hash it named, and dials a peer found in the v2 swarm under the v2 hash first. | MUST |
| FR-4 | The client MUST NOT create a data file until a piece containing that file is about to be written. | MUST |
| FR-5 | On add, the client MUST select a download directory: the directory chosen in the add flow, else the configured default, else the directory holding the `.torrent` file. The resolution MUST be recorded in the log. | MUST |
| FR-6 | The client MUST expose start, pause, resume, and remove-with-keep-data, and remove-with-delete-data, each with an undo window for remove. | MUST |
| FR-7 | The client MUST support re-verification: read every piece of a torrent's data, compare against v1 and/or v2 hashes as applicable, mark good pieces, and report missing/invalid piece counts. | MUST |
| FR-8 | The client MUST support setting a global default save path, plus a per-torrent save path. | MUST |
| FR-9 | The client MUST support moving a torrent's data to a new directory, either by OS file move or by copy-verify-delete, and MUST NOT remove source data until the destination verifies. | SHOULD |
| FR-10 | The client MUST enforce optional seeding limits, stopping a finished torrent when `uploaded / downloaded` reaches a ratio or when it has seeded for a set time, whichever comes first. Time paused or while the client is closed MUST NOT count. Each limit has a default in Settings, and a torrent MUST be able to follow it, use its own value, or have no limit. | MUST |
| FR-11 | The client MUST support an optional minimum seeding time in addition to the ratio limit, with the torrent pausing at whichever of the two is reached first. | SHOULD |
| FR-12 | The client MUST let users set and persist High, Normal, or Low priority for each torrent and file. Torrents claim shared bandwidth in that order, and each torrent then applies the same order to its files. New torrents and files start at Normal, and an unchecked file uses Do Not Download. The client MUST fetch only pieces that overlap selected files and keep shared boundary data in the session cache so unchecked files are not created. Piece policies and rarity order equally prioritised pieces. | MUST |
| FR-13 | The client MUST report per-torrent state as one of: `metadata`, `checking`, `downloading`, `seeding`, `paused`, `queued`, `error`, `stopped`, `done`. | MUST |
| FR-14 | The client MUST report a per-torrent status reason string (for example "tracker unreachable", "no seeds", "disk error", "waiting for file lock"). | MUST |

### 4.2 Networking and protocol (NET)

| ID | Requirement | Priority |
| --- | --- | --- |
| FR-15 | The client MUST implement the BitTorrent peer wire protocol: handshake, `keep-alive`, `choke`, `unchoke`, `interested`, `not interested`, `have`, `bitfield`, `have all`, `request`, `piece`, `cancel`, `port`, and `extended`. | MUST |
| FR-16 | The client MUST support TCP peer connections. It MUST support µTP (BEP 29) for inbound and outbound peer connections, on the listening port's UDP socket, which it shares with the DHT. It MUST dial over TCP first and over µTP after a failed TCP dial; the user MAY choose TCP only or µTP only. µTP is not used through the embedded VPN tunnel. | MUST |
| FR-17 | The client MUST implement DHT v1: `get_peers`, `announce_peer`, `find_node`, `ping`, and `get_nodes` for bootstrapping, with a routing table capped as specified in NFR-8. | MUST |
| FR-18 | The client MUST implement the peer extension `ut_pex` (BEP 11) when a peer advertises it. | MUST |
| FR-19 | The client MUST implement LSD (`0000http://…/` announce on the LAN multicast group) and MUST honour a user setting that disables it. | MUST |
| FR-20 | The client MUST support HTTP, HTTPS, and UDP trackers, and MUST treat an `announce` response as supporting compact peer lists, `peers6`, and BEP 41 peer ID prefixes. | MUST |
| FR-21 | The client MUST support `ut_metadata` (BEP 9) metadata exchange, capped as in NFR-9, and MUST fall back to `ut_pex` discovery when a peer lacks it. | MUST |
| FR-22 | The client MUST request UDP tracker scrapes (`action=2`) and reflect them in per-torrent peer counts. | SHOULD |
| FR-23 | The client MUST implement NAT-PMP (RFC 6886) and UPnP IGD v1 (`AddPortMapping`/`DeletePortMapping`) to map the listening port over TCP, and SHOULD map it over UDP as well, for µTP and the DHT. It MUST retry mapping on address change. | MUST |
| FR-24 | The client MUST request permission before it makes a socket non-loopback/listening, and MUST remember the answer for the session. | MUST |
| FR-25 | The client MUST maintain two independent peer sources per torrent (peers from trackers plus peers from DHT/PEX/LSD) and MUST NOT use peers learned from one torrent in another torrent, except by optional cross-seed matching on the info hash, which is off by default. | MUST |
| FR-26 | The client MUST enforce a global limit on simultaneously connected peers and per-torrent limits, both configurable, and MUST report a "peer limit reached" state reason rather than silently queueing without a message. | MUST |
| FR-27 | The client MUST use a 20-byte client ID prefix that is stable across runs and configurable, and MUST respect the 8-bit reserved byte. | MUST |

### 4.3 Data handling and verification (DAT)

| ID | Requirement | Priority |
| --- | --- | --- |
| FR-28 | The client MUST store all persistent session state in a single SQLite database, including torrent metadata, piece verification state, file allocation, peer lists (DHT and, optionally, per-torrent), and settings. | MUST |
| FR-29 | The client MUST store v1 piece hashes as 20 bytes per piece. v2 hashes are never truncated: BEP 52 truncates only the info hash, to 20 bytes, for the handshake and trackers. A hybrid's v2 half is checked when it is parsed: its `file tree` lists the v1 files, its pieces start on piece boundaries, and every piece layer hashes up to its file's `pieces root`. Piece layers are held at 32 bytes per piece while a torrent runs and are not stored separately: the saved `.torrent` holds them, and a restored torrent reads them from it. Layers fetched from peers for a v2 magnet will need their own storage (§1.3). | MUST |
| FR-30 | The client MUST use WAL mode for the database and MUST checkpoint on clean shutdown. | MUST |
| FR-31 | The client MUST implement piece verification on download completion and a re-verify on startup for any torrent marked incomplete or in an unclean-shutdown state. | MUST |
| FR-32 | The client MUST detect and repair sparse files (missing blocks) during verification using a file-mapping layer. | MUST |
| FR-33 | The client MUST set the Last-Write-Time and BEMT (BEP 47) modification time on a completed file, when the torrent supplies a creation date. | SHOULD |
| FR-34 | The client MUST use non-blocking file I/O with a bounded number of in-flight disk requests, and MUST fall back to synchronous reads when a path rejects async operations. | SHOULD |
| FR-35 | The client MUST detect and report the 4 GiB file size limit on FAT32/exFAT volumes. | MUST |
| FR-63 | The client MUST create data files sparse, so a first write near the end of a large file does not zero-fill what comes before it, and MUST NOT preallocate by writing zeros. When a torrent is added or its selection grows, the client MUST compare the bytes still to be written with the free space on the target volume and MUST warn, before any download starts, when they do not fit. A write that later fails for lack of space MUST put the torrent in `error` with the reason "disk full" (FR-14). | MUST |
| FR-64 | The client MUST find and ban a peer that sends data failing its hash. It MUST record which address sent each block of a piece. A failed piece one address sent alone MUST ban that address at once. For a failed piece with several senders it MUST keep each block's hash, and when a copy of the piece later passes it MUST ban each address whose block differed and clear the strike of each whose blocks matched. An address in a configurable number of failed shared pieces (default 3) MUST be banned as well. A banned address MUST be disconnected, not dialled, not taken from any peer source, and refused when it dials in, for that torrent until it is removed or the client exits. Banning MUST be possible to switch off, leaving the counting and logging. | MUST |
| FR-65 | The client MUST refuse peers whose address is in a user-chosen blocklist (eMule `.dat`, PeerGuardian `.p2p`, or address, range and CIDR lines, plain or gzipped, from a file or an http(s) URL fetched again on a schedule). A blocked address MUST NOT be dialled, and its connection attempts, TCP or µTP, MUST be refused before any handshake is read. Loading MUST NOT block the engine, and the list in force MUST stay until a new one has loaded. | MUST |
| FR-66 | The client MUST limit what one address may do: connections to one torrent (default 2, both directions), incoming connections across all torrents (default 8), and incoming connection attempts a minute (default 30, refused before the handshake). Loopback MUST be exempt. | MUST |
| FR-67 | The client MUST NOT dial an address that can never be a peer (unspecified, multicast, broadcast, reserved), and MUST NOT dial a local address (loopback, private, link-local, shared, unique-local) named by a tracker, the DHT or another peer unless the user allows it; one from local service discovery, the user or the client's own records MAY be dialled. | MUST |
| FR-68 | The client MUST ban an address from a torrent after a configurable number (default 3, 0 for never) of connections that broke the protocol, flooded it with requests it could not take, or held its requests through repeated timeouts without sending a block. IPv6 bans and strikes MUST cover a configurable prefix (default /64). | MUST |
| FR-69 | The DHT MUST follow BEP 42: it MUST move its node id to match the external address that nodes in at least three networks report, and save it; it MUST hold one node per address and one per /24 (/64) network in a bucket, a new id at the same address and port replacing the old entry; a node whose id matches its address MUST be able to take the place of one whose id does not in a full bucket; and the user MUST be able to require matching ids. | MUST |
| FR-72 | The client MUST let the user edit a torrent's or a pending magnet's trackers, one URL per line with a blank line between tiers, and MUST keep the edited list across restarts without changing the stored `.torrent` or link. A tracker that stays in the list MUST keep its announce schedule (NFR-20), one that is removed MUST be sent `stopped` if it holds our address, and a new one MUST be sent `started` at once. | SHOULD |
| FR-70 | Every parser a remote party can reach MUST have a fuzz target, and a seeded mutation test run with the other tests. | SHOULD |

### 4.4 User interface (UI)

| ID | Requirement | Priority |
| --- | --- | --- |
| FR-36 | The client MUST present a single window containing: a torrent list, an action panel, a menu bar, and a status bar. | MUST |
| FR-37 | The torrent list MUST show, per row: name, state, progress percentage, download rate, upload rate, peers connected / peers known, and a status reason when one applies. | MUST |
| FR-38 | The list MUST support multi-select and keyboard navigation (arrow keys, space to pause/resume, Enter for actions). | MUST |
| FR-39 | The action panel MUST provide: Add torrent, Add magnet, Start, Pause, Remove (keep data), Remove (delete data), Re-verify, Set limit, Set location. | MUST |
| FR-40 | The menu bar MUST contain: File, Edit, View, Options, Help. | MUST |
| FR-41 | The status bar MUST show global download and upload rates, total peers, listening port, and mapping status ("mapped" / "unmapped" / "off"). | MUST |
| FR-42 | The UI MUST run on a single UI thread that never performs network or disk I/O; it reads a shared view model. | MUST |
| FR-43 | The UI MUST redraw at a configurable rate (default 4 Hz) and MUST only repaint the changed rows. | SHOULD |
| FR-44 | The UI MUST show a progress bar per row and a tooltip with exact byte counts. | SHOULD |
| FR-45 | The UI MUST support a "compact" mode that hides rates and tooltips and shows only name, state, and a progress bar. | MAY |
| FR-46 | The UI MUST set an explicit DPI awareness (Per-Monitor V2) and render crisply at 100%, 125%, 150%, and 200% scaling. | MUST |
| FR-47 | The UI MUST support light and dark themes that follow the system setting, with a manual override in Options. | SHOULD |
| FR-48 | The UI MUST minimise to the system tray, and the tray icon MUST offer Show, Pause all, Resume all, and Exit. Settings MUST let the user make closing exit instead, keep a minimised window on the taskbar, and have Windows start Underpass at sign-in, with its window open or in the tray (`--tray`). Starting at sign-in MUST be off until chosen. | MUST |
| FR-49 | The UI MUST show a modal confirmation before removing a torrent with delete-data, naming the files. | MUST |
| FR-50 | The UI MUST show an error dialog for a failed action, and the same error MUST also appear in the log. | MUST |
| FR-51 | The UI MUST remain responsive while a torrent is added, verified, or moved. | MUST |
| FR-52 | The UI MUST render no web content and MUST link no web runtime. | MUST (from C-2) |
| FR-53 | The UI MUST show a scrollable file tree below the selected torrent's piece map. Folders can be expanded and collapsed. Each file shows its name, size, and completion percentage. In the file tree and the add dialog, Ctrl-click toggles individual rows, Shift-click selects a range, and a priority change applies to all selected files and descendants of selected folders. | MUST |
| FR-54 | The UI MUST localise all strings through a resource table so a second language can be added without code changes. | SHOULD |

### 4.5 Configuration and remote control (CFG)

| ID | Requirement | Priority |
| --- | --- | --- |
| FR-55 | The client MUST store settings in the SQLite database, including: paths, per-torrent and global limits, listen ports, RPC settings, theme, the units sizes and speeds are shown in, and UI rate. The window's size, position and maximised state MUST be stored too, and restored at the next start on a screen that is there. | MUST |
| FR-56 | The client MUST provide a settings dialog (native Win32) covering the FR-55 settings, validated before applying. Values an advanced user may tune (the memory pools, the send buffer per peer, connection attempts per torrent, the disk sync interval and size) MUST be listed with their unit, default and bounds in an Advanced dialog opened from it, take effect without a restart, and be held to their bounds when read from the database. The table of them lives in `underpass-core` (`tuning`) and is where the defaults are defined; a value added to the table appears in the dialog. | MUST |
| FR-57 | The client MUST run an HTTP RPC server, off by default, bound to `127.0.0.1`, providing: list torrents, add torrent (path or magnet), start, pause, remove, and a health endpoint. | MUST |
| FR-58 | The RPC server MUST require a per-user secret token, generated on first enable, passed in a request header, and compared in constant time. The token MUST be readable from the settings dialog and regenerable. | MUST |
| FR-59 | The RPC server MUST reject requests from non-loopback addresses, and MUST rate-limit to 20 requests/second per token. | MUST |
| FR-60 | The client MUST write a human-readable log to a rotating file (1 MiB per file, 5 files) and MUST mirror WARN and ERROR entries to the debug output. | MUST |
| FR-61 | The client MUST offer an export of the log, the session database, and per-torrent `.torrent` metadata for support bundles. | SHOULD |
| FR-62 | The client MUST accept a settings override from the command line for one run (e.g. `--download-dir`, `--no-rpc`, `--dht-off`). | SHOULD |
| FR-71 | The client SHOULD check for a newer release when the user chooses it, and MAY do so once a week when the user has turned that on; it MUST be off by default and MUST say what it sends before it is turned on. A check MUST be one request to the public releases page, through the same network path as other traffic, and MUST NOT download or run anything. The weekly check MUST mention each version once. | SHOULD |

### 4.6 Quality attribute requirements — memory (NFR-M)

These budgets are targets. They bound the process so that memory use stays predictable and free of
unbounded growth, and they are release-blocking only where the acceptance test says so. Reaching a
budget through a maintained library is preferred over a hand-rolled structure that hits it.

| ID | Requirement | Priority |
| --- | --- | --- |
| NFR-1 | The process working set, after 60 s with one active torrent and 50 connected peers, MUST be ≤ 250 MiB. | TARGET |
| NFR-2 | The process private bytes, idle with 100 paused torrents, MUST be ≤ 150 MiB. | TARGET |
| NFR-3 | The process private bytes MUST be ≤ 1.5 × NFR-1 for up to 500 torrents with 20 active and 2 000 connected peers. | TARGET |
| NFR-4 | The client MUST reach NFR-1 within 10 s of a no-torrent start. | TARGET |
| NFR-5 | The client MUST release all peer buffers, DHT buckets, and cached metadata within 5 s of becoming idle. | MUST |
| NFR-6 | Per-peer buffer accounting MUST be configurable, with a floor of 8 MiB across all peers; a default of 64 MiB total is provided. | MUST |
| NFR-7 | Every allocation of a piece block, peer buffer, and connection record MUST be a counted reservation against a global budget, and the client MUST refuse new connections or new block allocations rather than exceed the budget. | MUST |
| NFR-8 | The DHT routing table MUST be bounded, and the client MUST stop adding buckets beyond the bound. | MUST |
| NFR-9 | Metadata and piece-hash caches MUST be bounded, and the client MUST evict rather than grow. | MUST |
| NFR-10 | The client SHOULD use typed allocation in hot paths (arena, fixed-capacity, or `Box<[u8]>`) where it costs no clarity. General-purpose containers are acceptable when they keep the code readable. | SHOULD |
| NFR-11 | Buffer reuse MUST be implemented for the block pool and the piece write path. | TARGET |
| NFR-12 | The client MUST NOT spawn a second process to host UI or engine logic. Linked C or C++ runtime libraries are allowed (C-3). | MUST |
| NFR-13 | The process thread count SHOULD stay ≤ 16 under all loads, and MUST be reported in the status bar for support. | SHOULD |
| NFR-14 | The idle CPU usage with 100 paused torrents MUST be ≤ 1% of one core. | TARGET |

### 4.7 Quality attribute requirements — CPU and I/O (NFR-P)

| ID | Requirement | Priority |
| --- | --- | --- |
| NFR-15 | Disk write amplification MUST be ≤ 1.2× the piece data, from buffering a full piece and writing sequentially. | TARGET |
| NFR-16 | The client MUST write at most one in-flight block write per file, capped by a global in-flight block limit. | MUST |
| NFR-17 | A re-verify of a 20 GiB torrent MUST complete at ≥ 200 MiB/s of hashed throughput on a SATA SSD with SHA-NI. | TARGET |
| NFR-18 | Piece hashing MUST use the SHA-NI path when available, and the client MUST log which hashing path it selected at startup. | MUST |
| NFR-19 | The client MUST limit disk read-ahead for verification to a bounded queue. | MUST |
| NFR-20 | Announce scheduling MUST be a jittered timer, and the client MUST NOT re-announce a tracker more often than that tracker's stated `min interval` (or 60 s if unstated). | MUST |

### 4.8 Quality attribute requirements — reliability (NFR-R)

| ID | Requirement | Priority |
| --- | --- | --- |
| NFR-21 | A power loss during download MUST NOT corrupt the database; recovery MUST restore the last consistent session state. | MUST |
| NFR-22 | After an unclean shutdown, a re-verify MUST run for every torrent whose piece state was mid-write, before new downloads start. | MUST |
| NFR-23 | The client MUST detect a hash collision or hash mismatch on a completed piece and MUST re-download the affected piece, and MUST find the peer that sent the bad data (FR-64). | MUST |
| NFR-24 | File and directory paths MUST be handled without panics, including non-ASCII, long (>260 char), and reserved-name paths. | MUST |
| NFR-25 | Malformed `.torrent` files, malformed messages, and oversized protocol messages MUST be rejected without crashing or unbounded allocation. | MUST |
| NFR-26 | A tracker, peer, or DHT node sending a malformed or oversized response MUST be dropped and recorded, and MUST NOT grow process memory. | MUST |
| NFR-27 | Sparse blocks inside a piece marked present are detected during re-verification by hashing the file read path, and the affected piece is re-downloaded. | MUST |
| NFR-28 | The process MUST handle a full disk by pausing affected torrents and reporting a disk error state. | SHOULD |
| NFR-29 | The client MUST shut down cleanly within 3 s of an Exit request, flushing the database. | MUST |
| NFR-30 | There MUST be no unbounded growth in a 24-hour soak: the final private bytes MUST be within 15% of the private bytes at hour 1, at steady peer activity. | MUST |

### 4.9 Quality attribute requirements — security, privacy, quality (NFR-S)

| ID | Requirement | Priority |
| --- | --- | --- |
| NFR-31 | The RPC secret MUST be at least 32 bytes of random data, stored hashed, compared in constant time, and never logged. | MUST |
| NFR-32 | The RPC server MUST accept only `http://127.0.0.1` and MUST reject any request whose `Host` header is not loopback. | MUST |
| NFR-33 | The client MUST limit protocol message size (default 1 MiB, metadata messages capped separately) and MUST drop peers that exceed it. | MUST |
| NFR-34 | The client MUST validate and sanitise every filename in a `.torrent` before creating a path, rejecting `..`, absolute, and device-name components. | MUST |
| NFR-35 | The client MUST NOT log torrent names or peer addresses at INFO level; they appear only at DEBUG and are redacted at INFO. | SHOULD |
| NFR-36 | The client MUST support disabling all external connectivity (DHT, PEX, LSD, UPnP) with a single setting. | MUST |
| NFR-37 | The installer MUST be code-signed; the release process MUST produce a SHA-256 of the binary. | MUST |
| NFR-38 | The client MUST use ASLR, DEP, and CFG as the MSVC defaults provide, and MUST be built with `/GS` and control-flow guard. | MUST |
| NFR-39 | Log rotation MUST cap total log size at 5 MiB. | MUST |
| NFR-40 | The client MUST NOT phone home. The update check (FR-71), made only when the user asks or has turned it on, is the one exception. Any future telemetry requires an explicit, documented, per-user opt-in. | MUST |
| NFR-41 | The client MUST NOT include a crash reporter that uploads anything. | MUST |
| NFR-42 | Core code SHOULD target 80% line coverage. | TARGET |
| NFR-43 | MUST be reproducible: the same commit, `Cargo.lock`, and toolchain MUST produce the same binary on two clean machines. Build scripts that embed timestamps, paths, or random data MUST be avoided or normalised. | MUST |
| NFR-44 | The client MUST pass `cargo clippy` with no warnings in the release profile. | MUST |
| NFR-45 | The project's own `unsafe` code MUST be confined to the `underpass-ui` crate and to the blocks listed here, with a `// SAFETY:` comment on every `unsafe` block. Every other crate MUST declare `#![forbid(unsafe_code)]`, so the compiler enforces the rule. `underpass-ui` MUST deny `unsafe_op_in_unsafe_fn`, so each unsafe call inside an `unsafe fn` carries its own block and comment. Listed blocks: in the `underpass` crate, the IP Helper calls (best route, interface address, the adapter lookup and its state, interface-change notification), the process counters (thread count, private bytes) and the console attach at startup; in `underpass-disk`, its `sys` module's three calls, marking a new file sparse, reading a volume's free space (FR-63), and reading the user's Downloads folder from the shell. `unsafe` inside a dependency is a matter for the dependency's own audit. A Win32 UI is `unsafe` at every call, so a wrapper crate would move the calls without making them safer; the crate boundary and the forbid lint are what keep the rest auditable. | MUST |
| NFR-46 | The client MUST compile for `x86_64-windows-msvc` in a single `cargo build --release`. Build scripts and native dependencies are allowed (C-3); any that download at build time MUST be vendored or replaced with a build-time download-free alternative. | MUST |

### 4.10 Outgoing interfaces

| ID | Interface | Notes |
| --- | --- | --- |
| IF-1 | Local HTTP RPC on `127.0.0.1:<rpc_port>`, default port 24680, off by default | Token-authenticated, JSON request/response, 1 MiB body cap |
| IF-2 | HTTP/HTTPS/UDP tracker announce and scrape | Outbound only |
| IF-3 | BitTorrent peer wire over TCP and µTP over UDP | Inbound on the listened port, which requires user permission (FR-24) |
| IF-4 | DHT v1 over UDP, and LSD on the LAN multicast group | Outbound, plus DHT replies |
| IF-5 | NAT-PMP (UDP 5351) and UPnP IGD (UDP 1900 / TCP 52869) | Outbound |
| IF-6 | Local log file | Rotating, 5 MiB cap |
| IF-7 | Windows notification icon | In-window only, no shell extension, no browser extension |

---

## 5. Data model

### 5.1 Persistent entities

```sql
-- One database file, referenced by a single path. WAL mode.
-- Piece-hash BLOB columns hold 20-byte v1 hashes.

PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;   -- survives process crash; see NFR-21
PRAGMA foreign_keys = ON;

CREATE TABLE torrent (
  id              INTEGER PRIMARY KEY,
  info_hash       BLOB NOT NULL,        -- 20 bytes: v1 SHA-1
  info_hash_v2    BLOB,                 -- 20 bytes: truncated SHA-256 (v2)
  compat          TEXT NOT NULL,        -- v1 | v2 | hybrid | hybrid_unreconcilable
  name            TEXT NOT NULL,
  source          TEXT NOT NULL,        -- 'file' | 'magnet'
  metadata        BLOB,                 -- original .torrent bytes; NULL until metadata resolved
  total_length    INTEGER NOT NULL,
  piece_length    INTEGER NOT NULL,
  piece_count     INTEGER NOT NULL,
  v1_piece_hashes BLOB,                 -- piece_count * 20 bytes
  v2_piece_hashes BLOB,                 -- written empty: held 16-byte truncated roots, a misreading of BEP 52; v2 layers get their own table after 1.0
  download_dir    TEXT NOT NULL,
  added_at        INTEGER NOT NULL,
  completed_at    INTEGER,
  state           TEXT NOT NULL,        -- see FR-13
  reason          TEXT,                 -- see FR-14
  downloaded      INTEGER NOT NULL DEFAULT 0,
  uploaded        INTEGER NOT NULL DEFAULT 0,
  wanted          INTEGER NOT NULL DEFAULT 1,   -- reserved: always 1 in 1.0 (FR-11)
  ratio_limit     REAL,                 -- NULL = no limit
  seeding_time_limit INTEGER,           -- seconds; NULL = no limit
  dl_limit        INTEGER,              -- bytes/s; NULL = global default
  ul_limit        INTEGER,              -- bytes/s; NULL = global default
  priority       INTEGER NOT NULL DEFAULT 0,     -- reserved
  stopped_reason  TEXT,
  trackers        TEXT                  -- edited tracker list (FR-72); NULL = the metadata's own
);

CREATE TABLE file (
  torrent_id      INTEGER NOT NULL REFERENCES torrent(id) ON DELETE CASCADE,
  idx             INTEGER NOT NULL,
  path            BLOB NOT NULL,        -- sanitised components, joined at open time
  length          INTEGER NOT NULL,
  offset          INTEGER NOT NULL,
  piece_start     INTEGER NOT NULL,
  piece_end       INTEGER NOT NULL,
  PRIMARY KEY (torrent_id, idx)
);

-- Piece state. present=1 means the piece has been hashed and verified.
-- Unwritten (sparse) blocks inside a "present" piece are repaired by re-hash (NFR-27).
CREATE TABLE piece (
  torrent_id      INTEGER NOT NULL REFERENCES torrent(id) ON DELETE CASCADE,
  idx             INTEGER NOT NULL,
  present         INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (torrent_id, idx)
);

-- Peer records for a session. Dropped on startup; rebuilt from trackers/DHT/PEX.
CREATE TABLE peer (
  id              INTEGER PRIMARY KEY,
  source          TEXT NOT NULL,        -- 'tracker' | 'dht' | 'pex' | 'lsd'
  torrent_id      INTEGER REFERENCES torrent(id) ON DELETE CASCADE,  -- NULL = DHT node
  addr            TEXT NOT NULL,        -- 'ip:port'
  peer_id         BLOB,                 -- 20 bytes when known
  flags           INTEGER NOT NULL,     -- bitfield capability flags
  last_seen       INTEGER NOT NULL,
  UNIQUE (source, torrent_id, addr)
);
CREATE INDEX peer_addr ON peer (addr);

CREATE TABLE setting (
  key             TEXT PRIMARY KEY,
  value           BLOB                   -- text, integer, or json
);
```

### 5.2 Transients and their ceilings

These are the structures a client typically leaves unbounded. Each one gets an explicit ceiling, and
the client evicts or refuses rather than growing past it.

| Structure | Bound | Serves |
| --- | --- | --- |
| Piece availability reservoir | 10 000 samples per torrent | NFR-8 |
| In-memory piece bitmap for the active torrent set | 1 bit per piece, held only for downloading or verifying torrents | NFR-8 |
| DHT routing table | 1 024 buckets × 32 contacts | NFR-8 |
| DHT node list for bootstrap | 64 nodes | NFR-8 |
| Metadata cache | 1 048 576 bytes total | NFR-9 |
| Peer ID → transport map | 512 entries | NFR-9 |
| Block pool | 64 MiB default, 8 MiB floor | NFR-6 |
| DHT token cache | 64 tokens × 16 bytes | NFR-8 |
| Tracker scrape results | 1 per torrent, in memory | NFR-9 |

### 5.3 Directory layout on disk

```
%LOCALAPPDATA%\Underpass\
  session.db            -- the single SQLite database
  session.db-wal        -- WAL sidecar (checkpointed at shutdown)
  session.db-shm        -- shared-memory index (transient)
  logs\underpass.log          -- rotating, 5 files x 1 MiB
  config\               -- none; settings live in session.db
  cache\                -- bounded, evicted per NFR-9
```

A session saved under a former name, `%LOCALAPPDATA%\Nym Torrent\` or `%LOCALAPPDATA%\rTorrent Lite\`, is moved here on first start.

Portable mode places the same tree next to the executable.

### 5.4 Counters available for local reporting

Only the following aggregate counters may ever be reported. No per-torrent name and no peer
address leaves the process (NFR-34, NFR-39).

| Category | Counters |
| --- | --- |
| Download | Bytes downloaded, bytes uploaded, torrents active, torrents complete, total pieces verified, re-verify count |
| Peers | Peers connected, peers known, TCP connections, µTP connections, handshakes failed |
| Discovery | DHT queries sent/replied, tracker announces sent/failed, scrape counts, PEX messages received, LSD announces |
| Performance | Peak working set, peak private bytes, thread count, idle CPU share, disk bytes read/written |
| Errors | Malformed messages rejected, files rejected by name sanitisation, tracker errors, disk errors |

---

## 6. Architecture and design constraints

These are the structural decisions the implementation must make. Each is stated with the
requirement it serves.

### 6.1 Process and thread model

| Decision | Serves |
| --- | --- |
| A single process. No service, no helper processes, no WebView2 runtime. | C-2, NFR-12 |
| A small, fixed set of threads: UI, async I/O and timers, a blocking pool for disk and hashing, discovery, and the log flush task. Maximum 16. | NFR-13, NFR-17 |
| A current-thread Tokio runtime; blocking file operations and SHA hashing go to a dedicated pool sized for the disk and hashing throughput the client needs. | NFR-13, NFR-17 |
| The UI thread posts a view-model snapshot at 4 Hz and paints from the snapshot; it never blocks on I/O. | FR-42, FR-43 |
| A global `Budget` allocator wrapper accounts every piece block, peer buffer, and connection record, and refuses allocations past the configured ceiling. | NFR-7 |
| Shutdown is: stop announcing, close peers, flush and checkpoint SQLite, then exit, all within 3 s. | NFR-28 |
| One disk thread hashes and writes every finished piece, off the engine thread. A piece is announced to peers once written, and recorded as held in the database only once the disk thread has synced it (every 5 s or 64 MiB), all of a torrent's pieces in one transaction. At exit the disk thread finishes and syncs first; if that does not fit in the exit deadline the session is left marked unclean, so the next start re-verifies. The same thread reads the blocks peers ask for. | NFR-13, NFR-21, NFR-22, NFR-29 |
| The engine thread waits on one inbox and acts on each event as it arrives; a 250 ms pass remains for timed work. Each TCP peer connection, plain or inside the VPN tunnel, is two tasks on the Tokio runtime: one reads, decrypts and decodes messages for the engine, held to a byte credit the connection's peer-buffer reservation covers; one encrypts and writes what the engine queued, up to the 1 MiB send cap. Both wake the engine. | NFR-7, NFR-13, NFR-20 |

### 6.2 Data flow

```
                     ┌───────────────────────── UI thread ─────────────────────────┐
                     │  Win32 window: owner-drawn list, action panel, status bar     │
                     │  reads an immutable view-model snapshot (4 Hz)                │
                     └───────────────▲───────────────────────────┬───────────────────┘
                        snapshot    │                           │ user actions
                                     │                           ▼
  ┌─────────────────────────────────┴──────────────────────────────────────────┐
  │                          current-thread Tokio runtime                       │
  │  ┌────────────┐  ┌────────────┐  ┌────────────┐  ┌────────────┐  ┌────────┐ │
  │  │ peer wire  │  │ trackers   │  │ DHT v1     │  │ LSD        │  │ RPC    │ │
  │  │ (TCP/µTP)  │  │ HTTP/HTTPS │  │ routing tbl│  │ multicast  │  │ 127.0.0.1│ │
  │  │            │  │ +UDP       │  │ 1024 bkt   │  │            │  │ opt-in │ │
  │  └─────┬──────┘  └─────┬──────┘  └─────┬──────┘  └─────┬──────┘  └───┬────┘ │
  │        │               │               │               │             │      │
  │        └───────────────┴───────┬───────┴───────────────┴─────────────┘      │
  │                                ▼                                             │
  │  ┌──────────────┐  ┌────────────────┐  ┌──────────────┐  ┌──────────────┐  │
  │  │ piece        │  │ rarest-first   │  │ block pool   │  │ Budget       │  │
  │  │ availability │  │ selection      │  │ 64 MiB / 8  │  │ accountant   │  │
  │  │ reservoir    │  │ + endgame      │  │ MiB floor    │  │ (NFR-7)      │  │
  │  └──────────────┘  └────────────────┘  └──────┬───────┘  └──────────────┘  │
  │                                               ▼                             │
  │  ┌──────────────┐  ┌────────────────┐  ┌──────────────┐  ┌──────────────┐  │
  │  │ verification │  │ 20-byte v1     │  │ piece write  │  │ SQLite       │  │
  │  │ (re-hash)    │  │ piece hashes   │  │ path, 1 in-  │  │ (single db,  │  │
  │  │ SHA-NI/AVX2  │  │                │  │ flight/file  │  │  WAL)        │  │
  │  └──────────────┘  └────────────────┘  └──────────────┘  └──────────────┘  │
  └─────────────────────────────────────────────────────────────────────────────┘
```

### 6.3 Component responsibilities

| Component | Owns | Does not own |
| --- | --- | --- |
| `ui` | The window and dialogs, and the `unsafe` Win32 calls they make, each with a `// SAFETY:` comment (NFR-45) | Any policy |
| `budget` | The global memory accountant; refuses allocations past the ceiling | What is allocated |
| `store` | SQLite schema, migrations, piece-state writes | Peer sockets |
| `torrent` | `.torrent`/magnet parsing, hash sets, file layout, sanitised paths | Scheduling |
| `wire` | Peer message codecs, handshake, framing | Piece selection |
| `peer` | Connection lifecycle, choke/interest, per-peer buffers, µTP/TCP | Tracker logic |
| `select` | Rarest-first and endgame piece/peer selection from the reservoir | I/O |
| `disk` | Sparse-file mapping, sequential piece writes, block pool | Hashing policy |
| `hash` | SHA-1/SHA-256 with SHA-NI/AVX2, v2 Merkle verification | Which bytes to hash |
| `tracker` | Announce/scrape scheduling, compact peers, BEP 41 | Peer sockets |
| `dht`, `lsd`, `pex` | Discovery; bounded routing tables | Announce scheduling |
| `nat` | NAT-PMP and UPnP IGD mapping | Retry policy on address change |
| `rpc` | Loopback HTTP, token auth, rate limit | Torrent policy |
| `model` | The commands the window sends, the view model the engine publishes, the latest-snapshot slot, input helpers | Win32, any I/O |
| `ui` | Win32 window, DPI, themes | Any I/O |
| `log` | Rotating file, level filter, redaction | Crash handling |

### 6.4 Key design decisions and their rationale

| ID | Decision | Rationale | Serves |
| --- | --- | --- | --- |
| D-1 | The UI is direct Win32 with an owner-drawn list; no UI framework | A minimal window is a few hundred lines of Win32; a framework's renderer or engine is a separate process footprint (C-2) | C-2, NFR-1, NFR-12 |
| D-2 | Peer buffers and block pool are pooled and bounded, with a counted reservation per allocation | Bounds the largest variable in the memory profile; refusal beats silent growth | NFR-6, NFR-7 |
| D-3 | Piece selection is rarest-first with an endgame phase, fed by a fixed-size availability reservoir | Rare pieces are found with fewer connections; a fixed reservoir removes the need for per-piece counters | NFR-8, NFR-9 |
| D-4 | Piece hashes are read per torrent, only for the torrent being verified or downloaded. v2 hashes are kept at their full 32 bytes: BEP 52 truncates only the info hash. A hybrid keeps no v2 piece layers before 1.0, since it is verified through its v1 hashes | Keeps hashing state off the heap for most torrents, without weakening a hash | FR-29, NFR-1 |
| D-5 | The single SQLite database replaces the traditional `.torrent` re-download and a piece-index sidecar | One state store means one checkpoint, one recovery path, one file to back up | C-5, FR-28, NFR-21 |
| D-6 | Metadata arrives via `ut_metadata` with a hard byte cap, and metadata for many torrents is streamed from the cache | The single largest transient allocation in a client is "all inflight metadata for all magnet torrents" | FR-21, NFR-9 |
| D-7 | DHT routing table, DHT node list, token cache, and peer-ID map are fixed-capacity | Bounds the discovery subsystem independently of user activity | NFR-8 |
| D-8 | The runtime is single-threaded with a small blocking pool | Thread stacks are resident memory; the async work plus a modest blocking pool stay inside NFR-13 | NFR-13, NFR-17 |
| D-9 | Typed, fixed-capacity allocation is used in hot paths (arena for piece maps, `Box<[u8]>` for hashes, ring buffers for the reservoir) where it is straightforward | Keeps the largest tables flat and avoids long-lived fragmentation | NFR-10, NFR-29 |
| D-10 | The UI is driven by a 4 Hz view-model snapshot rather than per-event repaints | Keeps paint cost and cross-thread traffic low on a minimal surface | FR-42, FR-43 |
| D-11 | RPC is a loopback-only, token-authenticated, optional HTTP endpoint with a 1 MiB cap | Enables scripting and health checks with no default listening TCP port | C-8, FR-57 to FR-59, NFR-30, NFR-31 |
| D-12 | Failure handling is state-based: a torrent's `reason` field is the single source of user-visible failure text, mirrored to the log | Avoids a separate error surface and keeps the UI minimal | FR-13, FR-14, FR-50 |
| D-13 | The project's own `unsafe` is confined to `underpass-ui` and the blocks NFR-45 lists, each with a `// SAFETY:` comment, and every other crate forbids it; dependencies are pinned through `Cargo.lock` so a C/C++ dependency or build script stays reproducible (NFR-43) | Keeps the security posture auditable, with the compiler enforcing the boundary, while leaving the dependency space open | NFR-38, NFR-43, NFR-45, NFR-46 |
| D-14 | The dependency set is chosen for development speed and correctness. A maintained crate is preferred over in-tree code, and a C/C++ dependency is acceptable where the library is the safer or cheaper path (C-3) | The memory budgets in §4.6 leave room for library overhead, and the remaining effort is better spent on protocol correctness | C-3, NFR-1, NFR-2 |
| D-15 | Plugins are trusted, safe Rust workspace crates compiled behind Cargo features and registered at startup. A plugin that cannot start is turned off with its reason shown (FR-50); only one that declares itself fail-closed, a VPN, stops the start. A plugin checks its own settings and names the plugins it turns off; a network stack it registers is installed by the host once, before any torrent socket. | Engine-thread callbacks share the blocking pool, counted budgets, shutdown deadline and session database. | C-5, NFR-7, NFR-12, NFR-13, NFR-29, NFR-38, NFR-43, NFR-45 |
| D-16 | The program version is a date, `YYYY.M.D.HHMM` in UTC, taken from the commit time by `crates/version`. A build from a modified tree uses the current time. Trackers see only the date. | Versions need no manual bump, and the same commit still gives the same binary | NFR-43 |

### 6.5 Module layout

```
underpass/
  Cargo.toml                    # workspace, Cargo.lock-pinned deps, [profile.release] opts
  crates/
    core/                       # no_std-friendly domain types: hashes, pieces, files
    ui/                         # the window; holds the project's Win32 unsafe (NFR-45)
    store/                      # SQLite schema, migrations, piece-state I/O
    torrent/                    # .torrent + magnet parsing, v1/v2/hybrid, path sanitisation
    wire/                       # peer message encode/decode, length-prefixed framing
    peer/                       # connection lifecycle, buffers, choke/interest
    select/                     # rarest-first, endgame, reservoir
    disk/                       # sparse mapping, piece writes, block pool
    hash/                       # SHA-1/SHA-256, SHA-NI/AVX2, v2 Merkle
    tracker/                    # HTTP/HTTPS/UDP announce + scrape, BEP 41, ut_metadata
    dht/                        # v1 routing table, get_peers, find_node
    lsd/                        # multicast announce
    pex/                        # ut_pex codec and state
    nat/                        # NAT-PMP, UPnP IGD
    rpc/                        # loopback HTTP, token auth, rate limit
    budget/                     # global memory accountant
    ui/                         # Win32 window, view model, DPI, themes
    log/                        # rotating file, redaction
  tests/
    corpus/                     # .torrent fixtures: v1, v2, hybrid, malformed
    soak/                       # 24-hour steady-peer soak (NFR-29)
```

---

## 7. Acceptance criteria

Each criterion is a pass/fail check with a named measurement. All "MUST" requirements must pass
before the 1.0 release is tagged. Criteria marked **advisory** in section 7.1 are recorded
measurements that do not gate the release.

### 7.1 Memory

AC-1, AC-2, and AC-3 measure footprint against the budgets in NFR-1 to NFR-3. They are advisory:
the measurements are taken and recorded at every release, and a miss is reported and tracked, but
it does not block the tag. AC-4 through AC-7 remain blocking because each one verifies a MUST
requirement rather than a footprint budget (NFR-5, NFR-7, NFR-30, NFR-12, and C-2).

| ID | Check | Pass condition | Blocking |
| --- | --- | --- | --- |
| AC-1 | Start the client, add one torrent, run 60 s with 50 connected peers (a local test peer farm is provided for this purpose). | Peak working set ≤ 250 MiB | Advisory |
| AC-2 | Idle the client with 100 paused torrents for 30 s. | Private bytes ≤ 150 MiB | Advisory |
| AC-3 | Run 500 torrents, 20 active, 2 000 connected peers, 15 min. | Private bytes ≤ 1.5 × AC-1 working set | Advisory |
| AC-4 | Release all peers and DHT activity, wait 5 s. | Block-pool, peer-buffer, and metadata high-water marks report zero live reservations (NFR-5) | Yes |
| AC-5 | Set the block pool floor to 8 MiB and stress it. | The client refuses new block allocations and reports "budget reached"; it does not exceed 8 MiB of block memory (NFR-7) | Yes |
| AC-6 | Soak 24 h at steady peer activity. | Final private bytes within 15% of hour-1 private bytes (NFR-30) | Yes |
| AC-7 | Inspect the process tree during any UI operation. | Exactly one process, no WebView2 or other helper, ≤ 16 threads (C-2, NFR-12) | Yes |

### 7.2 Function

| ID | Check | Pass condition |
| --- | --- | --- |
| AC-8 | Add a v1 `.torrent` from the corpus. | Parses, allocates sparse files, downloads, seeds, verifies |
| AC-9 | Add a v2-only `.torrent` from the corpus. | Parses under its truncated SHA-256 info hash, downloads with every file on a piece, and verifies each piece against the v2 Merkle tree (FR-3) |
| AC-10 | Add a hybrid `.torrent` from the corpus. | Parses, downloads and verifies through its v1 half, rejects if the corpus item is marked hybrid-unreconcilable |
| AC-11 | Add a magnet link with no tracker. | Resolves metadata via `ut_metadata` from a local peer within 60 s |
| AC-12 | Resume after `kill -9` (or `Stop-Process -Force`) mid-download. | On restart, re-verify runs first, progress resumes from the last verified piece, no data loss beyond the in-flight piece |
| AC-13 | Toggle every UI action in FR-39 and each menu in FR-40. | Each produces its documented effect, and errors appear both in the dialog and the log |
| AC-14 | Close the window. | Client minimises to tray; tray menu shows Show, Pause all, Resume all, Exit |
| AC-15 | Set a seeding-ratio limit of 1.0 on a torrent, then download. | The torrent pauses automatically once uploaded/downloaded reaches 1.0 |

### 7.3 Performance

| ID | Check | Pass condition |
| --- | --- | --- |
| AC-16 | Re-verify a 20 GiB torrent on a SATA SSD. | ≥ 200 MiB/s hashed throughput, with the startup log naming the SHA-NI path |
| AC-17 | Download a torrent and count disk bytes written. | ≤ 1.2 × piece data written |
| AC-18 | Idle 1 h with 100 paused torrents. | CPU ≤ 1% of one core; status bar shows a thread count ≤ 16 |
| AC-19 | Re-announce against a tracker with `min interval` 900 s. | No announce occurs before 900 s ± the jitter window |

### 7.4 Security, reliability, quality

| ID | Check | Pass condition |
| --- | --- | --- |
| AC-20 | Call the RPC endpoint without a token, with a wrong token, from a non-loopback address, and with a non-loopback `Host` header. | All four are rejected and logged at WARN |
| AC-21 | Feed the parser a corpus of malformed, truncated, and hostile `.torrent` files. | Each is rejected with a reason; no crash, no unbounded allocation |
| AC-22 | Feed a peer a message with an oversized length prefix. | The peer is dropped; process memory unchanged (NFR-33) |
| AC-23 | Add a torrent containing `..\..\evil`, `CON`, and a 300-character path. | All are sanitised or rejected (NFR-34) |
| AC-24 | Kill the process during a write, restart. | Database opens without error; state matches the last checkpoint (NFR-21) |
| AC-25 | Run `cargo clippy --release`. | Zero warnings |
| AC-26 | Grep the project's own source for `unsafe`. | Every occurrence is inside `underpass-ui` or a block NFR-45 lists, each with a `// SAFETY:` comment; every other crate declares `#![forbid(unsafe_code)]` (NFR-45) |
| AC-27 | Build the same commit and `Cargo.lock` on two clean machines. | Byte-identical binary (NFR-43) |
| AC-28 | Scan the binary and the process tree. | No web runtime and no network calls other than those the user enabled (C-2, NFR-12) |
| AC-29 | Exercise the UI at 100%, 125%, 150%, 200% scaling. | Text and progress bars are crisp and not clipped (FR-46) |
| AC-30 | Read the log at INFO level. | No torrent name and no peer address appears (NFR-35) |
| AC-31 | Download from a seeder that serves corrupt data, then from an honest one at another address. | The corrupt seeder is banned after its first piece, disconnected, not redialled and refused inbound; the honest one is never banned; the download completes (FR-64) |
| AC-32 | Offer one torrent several seeders at one address, with loopback held to the limits. | Only the per-address number connect (FR-66) |
| AC-33 | Connect to a torrent three times from one address, each time sending a zero-length request. | The address is banned after the third and its next handshake is not answered (FR-68) |
| AC-34 | Feed a peer's PEX a private, a multicast and an unspecified address. | None is queued; the private one is queued when local discovery or the user names it (FR-67) |

---

## 8. Open questions

| ID | Question | Blocks | Default if unanswered |
| --- | --- | --- | --- |
| Q-1 | Should the piece-hash tables live in the SQLite file or in a memory-mapped sidecar? The single-file rule (C-5) favours SQLite, but a 100k-piece torrent's hash set is a 2 MB blob read on every verify. | D-4 | Store in SQLite; read per torrent on demand |
| Q-2 | Is the NFR-1 memory budget of 250 MiB measured as working set or private bytes? The two differ by 10–25% depending on the OS. | NFR-1 | Report both; the budget applies to working set, private bytes to NFR-2 |
| Q-3 | Should µTP be enabled by default? It is a MUST for outbound and adds a second transport to maintain. | FR-16 | Enabled by default; Options > Settings > Advanced > Peer protocol chooses TCP only, both (TCP first), or µTP only |
| Q-4 | Should the RPC port be a fixed 24680 or ephemeral? A fixed port is script-friendly; ephemeral is quieter. | FR-57 | Fixed 24680, off by default, loopback only |
| Q-5 | What is the support window for Windows 10 22H2? | A-1, C-1 | Supported for the 1.0 series |

---

## Appendix A — Requirement index by identifier

| Range | Topic |
| --- | --- |
| C-1 … C-9 | Technical constraints |
| FR-1 … FR-14 | Torrent management |
| FR-15 … FR-27 | Networking and protocol |
| FR-28 … FR-35, FR-63, FR-64 | Data handling and verification |
| FR-36 … FR-54 | User interface |
| FR-55 … FR-62 | Configuration and remote control |
| NFR-1 … NFR-14 | Memory |
| NFR-15 … NFR-20 | CPU and I/O |
| NFR-21 … NFR-30 | Reliability |
| NFR-31 … NFR-46 | Security, privacy, quality |
| IF-1 … IF-7 | Interfaces |
| D-1 … D-13 | Design decisions |
| A-1 … A-6 | Assumptions |
| Q-1 … Q-5 | Open questions |
| US-1 … US-10 | User stories |
| AC-1 … AC-31 | Acceptance criteria |

## Appendix B — Release checklist

A 1.0 release is cut when all of the following hold.

- [ ] Every MUST requirement in section 4 is implemented and demonstrated.
- [ ] The memory budgets in §4.6 are measured and recorded (NFR-1, NFR-2, NFR-3). Advisory: a miss is reported and tracked, and does not block the tag.
- [ ] All blocking acceptance criteria AC-4 … AC-30 pass, with measurements recorded. AC-1, AC-2, and AC-3 are recorded as advisory.
- [ ] The 24-hour soak (AC-6) shows no memory growth.
- [ ] `cargo clippy --release` is clean (AC-25); the `unsafe` audit (AC-26) passes.
- [ ] The build is reproducible (AC-27) and signed (NFR-37).
- [ ] A Windows 11 x64 installer and a portable build are produced (C-1).
- [ ] The user guide covers add, monitor, control, verify, limits, tray, RPC, and troubleshooting.
