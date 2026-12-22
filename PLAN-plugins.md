# Plan: a plugin architecture

## Decision

Plugins are **compiled in**: Rust traits, a registry built at startup, and one crate per plugin behind a Cargo feature. Nothing is loaded at runtime.

This keeps every requirement that a runtime-loaded plugin would break:

| Requirement | Why compiled-in plugins keep it |
|---|---|
| NFR-12 (one process) and NFR-13 (≤ 16 threads) | Plugins run on the engine thread and use the existing blocking pool. They may not start threads. |
| NFR-7 (counted allocations) | Per-peer and per-block state goes through `underpass-budget`, the same as the core. |
| NFR-38 and NFR-45 (CFG, `unsafe` kept in one place) | No FFI and no foreign ABI. A plugin is ordinary safe Rust. |
| NFR-43 (reproducible builds) | Plugins are workspace crates pinned by `Cargo.lock`. |
| C-5 (one SQLite file) | Plugin settings go in a `plugin_setting` table in `session.db`, not in their own files. |

Release builds abort on panic (`panic = "abort"`), so a plugin is trusted code. It gets the same review, clippy (NFR-44) and tests as the core.

Add this as design decision **D-15** in `REQUIREMENTS.md`.

## The shape

```
crates/
  plugin/              underpass-plugin: the API. Traits, events, Registry, HostCtx. Depends on core only.
  plugins/
    tracker/           built-in: today's announcer as a PeerSource
    dht/               built-in: DhtDriver as a PeerSource
    lsd/               built-in: LsdDriver as a PeerSource
    natpmp-upnp/       built-in: NatDriver as a PortMapper
    tit-for-tat/       built-in: today's Choker as a ChokePolicy
    sequential/        new: in-order pieces, so a video can play while it downloads
    wireguard/         new: WireGuard, by binding to its adapter or running the tunnel in-process, with a kill switch
    on-complete/       new: event hook that moves data or runs a program when a torrent finishes
    folder-rules/      new: picks a new torrent's folder from the kind of content it holds
  underpass/
    src/host/          the plugin host, split out of main.rs
```

### The `Plugin` trait

```rust
pub trait Plugin {
    fn info(&self) -> PluginInfo;                       // id, name, version, default on/off
    fn init(&mut self, reg: &mut Registrar, ctx: &mut HostCtx) -> Result<(), PluginError>;
    fn tick(&mut self, _ctx: &mut HostCtx) {}           // 4 Hz, on the engine thread
    fn on_event(&mut self, _ev: &Event, _ctx: &mut HostCtx) {}
    fn shutdown(&mut self, _ctx: &mut HostCtx, _deadline: Instant) {}  // shares the 3 s exit (NFR-29)
}
```

In `init` a plugin registers the extension points it provides through `Registrar`.

`HostCtx` is the only thing a plugin gets to work with:
- Read-only torrent views: id, name, state, progress, rates, files.
- `submit(Command)`: actions go through the same command path the window and RPC use, so there is a single control path.
- `settings()`: namespaced key/value storage backed by SQLite.
- `spawn_blocking`: the existing pool in `crates/engine/src/net.rs`.
- `budget()`: the memory accountant.
- `log`: redaction applies (NFR-35).

### Extension points

| Point | Trait | Built-in default | Fed from |
|---|---|---|---|
| Piece order (FR-12) | `PiecePolicy` → per-torrent `PiecePriority` | rarest first (`NoPreference`) | `crates/select/src/priority.rs` (already exists, not yet wired in) |
| Upload slots | `ChokePolicy` | tit-for-tat | `crates/engine/src/choke.rs` |
| Peer admission | `PeerFilter`: accept or reject an address | allow all | dial and accept paths in `session.rs` |
| Peer discovery | `PeerSource`: started/stopped/poll → addresses | tracker, DHT, LSD | `run_loop` in `main.rs` |
| Save folder (FR-5) | `DirectoryPolicy`: a folder for a torrent that is about to be added | the default or last-used folder | the add preview and adds that name no folder, in `commands.rs` and `storage.rs` |
| Port mapping | `PortMapper` | NAT-PMP + UPnP | `nat_driver.rs` |
| Sockets | `NetworkPolicy`: bind address, interface up/down | any interface | every `bind`/`connect` (about 8 call sites) |
| Events | `on_event(Event)` | — | added, state changed, completed, error, removed, exiting |
| RPC | `RpcCommand`, served at `plugin/<id>/<name>` | — | `crates/rpc/src/endpoints.rs` (same token and rate limit) |
| UI | `MenuItem`, `Column` (a text value per row, added to the 4 Hz snapshot) | — | `crates/ui/src/model.rs` |

Rules every plugin follows:
- **Never block the engine thread.** The host times each plugin's `tick`, `on_event` and policy calls with the existing `TickLaps`, and logs any that take more than 5 ms. Slow work goes to `spawn_blocking`.
- **State stays bounded** (NFR-8, NFR-9). Per-peer state is a counted reservation.
- **Hot-path hooks are synchronous and cheap.** Policies are called inside the selector and the choker, so they get plain data snapshots, never `HostCtx`.

## Steps

Each step is its own stacked branch off the previous one, tested on its own, with `bbb.torrent` as the live test.

### P1. Host and API (`plugin-host`): no change in behaviour

- Create `underpass-plugin` with `Plugin`, `Registrar`, `HostCtx`, `Event` and `Registry`.
- Split `main.rs` into `host/` modules: run loop, command handling, RPC glue, torrent handle, add/move. The `Discovery { lsd, nat }` borrow and the separate `dht` argument are replaced by the registry.
- Emit events where the state already changes: `handle_command`, `collect_checks`, `apply_seeding_limits`, the completion check.
- Add a `plugin_setting(plugin, key, value)` table and a schema migration.
- `--plugins` lists the compiled-in plugins and whether each is on. `--enable-plugin` / `--disable-plugin` switch them.

**Test:** every existing test passes. A bbb download and seed behaves exactly as before, with the same announce log and the same timings. A test plugin receives every event in the right order.

### P2. Engine policies (`plugin-policies`)

- Connect `PiecePriority` to the selector, which delivers FR-12. Rarity stays the tie-break.
- Put `ChokePolicy` behind a trait. Today's `Choker` becomes the `tit-for-tat` plugin, unchanged.
- Add `PeerFilter` on the dial and accept paths, ready for a blocklist plugin later.
- New `sequential` plugin: pieces in order, with a small read-ahead window still rarest first.

**Test:** unit tests that the selector honours the priority and that rarity breaks ties. With `sequential` on, bbb's first pieces complete first, and `Big Buck Bunny.mp4` plays partway through the download.

### P3. Discovery as plugins (`plugin-discovery`)

- `PeerSource` and `PortMapper` traits. The tracker, DHT, LSD and NAT drivers become built-in plugins.
- `--no-dht`, `--no-lsd` and `--no-upnp` turn into plugin switches. NFR-36's single "no external connectivity" setting turns off every source except trackers.
- PEX stays inside the session because it lives on the peer wire. It gets an on/off switch.

**Test:** bbb finds peers from each source the same as before. Each `--no-*` flag still works. With everything turned off, only trackers are contacted, checked in the log.

### P4. Network stack and WireGuard (`plugin-wireguard`)

The VPN is WireGuard. Windows can run it in two ways, and they need different designs:

| | **A. Bind to the WireGuard adapter** | **B. WireGuard inside Underpass** |
|---|---|---|
| How | The user runs the official WireGuard client. Underpass binds every socket to its tunnel adapter. | Underpass reads a `.conf` file and runs the tunnel itself. Packets go through a userspace TCP/IP stack, so no adapter is created. |
| Admin rights | The WireGuard client needs them to create its adapter. | None, so C-6 holds. Creating an adapter (wintun) needs admin. |
| What uses the VPN | Whatever the user routes over it, often the whole PC. | Only Underpass: it splits torrent traffic from everything else by design. |
| Cost to build | Small: a bind address and an adapter watcher. | Large: every socket becomes a virtual one, plus a crypto and TCP stack on the engine thread. |
| New dependencies | None | `boringtun` (WireGuard Noise protocol) and `smoltcp` (TCP/IP stack). Check both are maintained before committing to them. |

**Recommendation:** build both, A first. A is cheap and proves that every socket goes through one place. B then adds a second implementation of the same trait.

**P4a. One network stack, plus adapter binding (A)**
- `NetworkPolicy` grows into a `NetStack` trait that creates sockets (`tcp_connect`, `tcp_listen`, `udp_bind`) and resolves names. It no longer just picks a bind address. Every socket goes through it: peer TCP, µTP/UDP, the listener, DHT, LSD, tracker HTTP/UDP and NAT. The default `OsStack` wraps today's std, tokio and socket2 calls.
- **DNS goes through the stack too.** Today three places call the system resolver: `crates/tracker/src/http.rs:210`, `crates/tracker/src/udp.rs:115` and `crates/dht/src/routing.rs:390`. Through a VPN, those lookups would leak outside the tunnel.
- `wireguard` plugin, adapter mode: bind to the WireGuard tunnel adapter, chosen by name.
  - **Kill switch:** when the adapter goes down or loses its address, close the peers and stop every torrent's networking, with the reason "Waiting for VPN" (D-12). Resume and re-announce when it comes back. Nothing ever falls back to the normal connection.
  - Turn off LSD and router UPnP while it is on, because both would leak to the LAN.
- Adapter watching uses IP Helper (`GetAdaptersAddresses`, `NotifyIpInterfaceChange`). The `unsafe` code stays with the existing Win32 code, behind `// SAFETY:` comments.

**Test:** unit tests of the kill switch states. Live on bbb with the WireGuard client: every socket's local address is the tunnel's (checked with `netstat`), and no DNS query leaves outside the tunnel. Turning the tunnel off stops traffic within one tick and shows the reason. Turning it back on resumes.

**P4b. WireGuard inside Underpass (B)**
- The `wireguard` plugin gets a built-in mode: read a standard WireGuard `.conf` file (interface key, address, DNS, peer endpoint, allowed IPs) and store it in `plugin_setting`. Store the private key in the database too, never in the log (NFR-35).
- A `WgStack` implements `NetStack`. One real UDP socket carries the tunnel, `boringtun` encrypts and decrypts, and `smoltcp` turns packets into TCP and UDP sockets for the engine. It all runs on the engine thread, with no new threads (NFR-13). Socket buffers are counted reservations (NFR-7).
- DNS goes to the `.conf` file's DNS server, through the tunnel.
- Kill switch: if no handshake succeeds within the timeout, or the session expires, stop with "Waiting for VPN", the same as A. No traffic ever goes to `OsStack`.
- **Inbound peers.** A tunnel has no open port unless the provider forwards one. Support NAT-PMP against the tunnel gateway, which some providers use for port forwarding. Without it, peers connect outbound only.
- **Limits to measure.** ChaCha20 and the userspace TCP stack both run on the single engine thread. Measure the throughput ceiling on bbb before committing to B as the default.

**Test:** unit tests of `WgStack` against a loopback WireGuard peer (a second `boringtun` instance in the test). Live: bbb downloads with only the `.conf` file and no WireGuard client installed. The peers see the tunnel's exit address. Blocking the endpoint triggers the kill switch. Report the throughput compared with A.

### P5. Event hooks (`plugin-hooks`)

- `on-complete` plugin: move finished data to a folder through the existing background move, and, opt-in, run a user-chosen program with the torrent's path.
- The program is the user's own tool, not UI or engine logic, so NFR-12 still holds. It runs detached, with no shell and no window, and it is off by default.

**Test:** completing bbb moves it or runs a test program exactly once, including after a restart part way through a download.

### P6. RPC and UI extensions (`plugin-rpc-ui`)

- RPC: `plugins` lists them, and `plugin/<id>/<name>` dispatches to the plugin, behind the same token and rate limit (FR-59).
- UI: plugin menu items in the context menu, at most one plugin column, and a Plugins page in the settings dialog for turning plugins on and off and changing their settings.
- **Depends on the step 6 settings dialog (FR-56)**, so it lands after that.

**Test:** RPC end-to-end script: list the plugins, call a plugin command, check that a wrong token is refused. In the window: toggle `sequential` on bbb and watch the piece map change order.

## Order

P1 → P2 → P3 → P4a → P4b → P5 → P6.
- P1 is the foundation and should not change any behaviour.
- P2 is small and delivers FR-12.
- P3 has to come before P4, because WireGuard needs every discovery socket to go through the network stack.
- P6 waits for the settings dialog.

## Decisions (2026-12-03)

1. **WireGuard mode:** both. A (bind to the WireGuard adapter) first in P4a, then B (WireGuard inside Underpass) in P4b.
2. **Branch point:** stack on `control-and-fairness` (e2f2ff2). The first branch is `plugin-host` for P1, and each later step stacks on the one before.

## Status

Implemented on stacked branches off `control-and-fairness` (`e2f2ff2`). D-15 is in `REQUIREMENTS.md`.

| Step | Branch | Commit |
|---|---|---|
| P1 | `plugin-host` | `424b4ac` |
| P2 | `plugin-policies` | `84e7651` |
| P3 | `plugin-discovery` | `26e8ec2` |
| P4a | `plugin-wireguard` | `9395bc9` |
| P4b | `plugin-wireguard-embedded` | `ce7cab0` |
| P5 | `plugin-hooks` | `52e1c04` |
| P6 | `plugin-rpc-ui` | `ea835d9`, `200cff3` |

P6 is checked by `plugin_list_and_per_torrent_command_use_authenticated_rpc` (list, command, wrong token) and by `a_sequential_policy_asks_for_the_first_window_ahead_of_a_rarer_piece` (a plugin's piece policy).

**2026-12-21: the `sequential` plugin is retired.** The built-in piece orders (`PLAN-picking.md`) do the same and more: Sequential is an order in Settings > Piece picking and per torrent in the torrent menu. On the first start after the change, torrents the plugin ordered get the Sequential order as their own, once. `--enable-plugin sequential` and `--disable-plugin sequential` are accepted with a warning. No plugin switches on or off live any more (`LIVE_SWITCHES` is empty); the mechanism stays for a later one. The plugin-RPC test now uses `folder-rules`.

Still manual, on `bbb.torrent`: an unchanged download after P1, playback part way through a sequential download, the WireGuard adapter and in-process kill switches, throughput of B against A, and one completion move that survives a restart.
