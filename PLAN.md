# Plan: step 5, control and fairness

Steps 1 to 4 are done, each on its own branch:

| Step | What | Branch | Commit |
|---|---|---|---|
| 1 | Non-blocking networking | `nonblocking-peer-discovery` | 8b50e02 |
| 2 | Data and resume correctness | `resume-and-data-safety` | f3f9189 |
| 3 | Piece selection and background verify | `fast-piece-selection` | 929318a |
| 4 | Memory budgets | `memory-budgets` | 925e1c4 |

Step 5 covers the control features, plus two leftovers from earlier steps that hurt day-to-day use. Each part is tested on its own, with `bbb.torrent` as the live test where it applies. The large torrents stay untouched.

## 1. Tell trackers when a torrent stops

**Now:** pausing, hitting the ratio limit, removing a torrent or exiting never sends trackers the `stopped` message. Trackers keep handing out our address for up to an hour, and peers keep dialling a client that has gone away.

**Plan:**
- Send `stopped` on pause, ratio stop and remove, with a short timeout, on the background announce path.
- On exit, send `stopped` to every running torrent, waiting at most 2 s. This fits the spec's shutdown sequence: stop announcing, close peers, flush the database, exit within 3 s.
- On resume, send `started` again.

**Test:** check the announce log during a bbb pause and resume, and time how long exit takes.

## 2. Choking (deciding who we upload to)

**Now:** every peer is unchoked (allowed to download from us) the moment it connects, and stays that way. There is no limit on how many peers we upload to at once, and peers who upload to us get no preference over those who don't.

**Plan:** the standard tit-for-tat scheme.
- Every 10 s, unchoke the 4 peers that are interested in our data and sending to us fastest. While seeding, rank by how fast they take data from us instead.
- Every 30 s, give one more slot to a peer chosen at random, so new peers get a chance.
- Requests from choked peers are dropped, and their queued requests are cleared.
- This lives in the engine; the per-peer speeds come from the counters already kept.

**Test:** unit tests of the ranking and rotation with simulated peers. On bbb, watch the upload slots rotate in the status log.

## 3. Speed limits

**Now:** global and per-torrent download/upload limits can be set in the window and are saved, but nothing applies them.

**Plan:**
- Token buckets (allowances that refill each second): one global, plus one per torrent.
- **Upload:** a block is sent only when both allowances have room. This fits the step 4 upload queue, which already sends a block only when the connection has room.
- **Download:** stop sending new requests once the allowance is used up. Blocks already in flight still arrive, so the limit is approximate within a second, which is how most clients do it.
- Add global limits to the settings database, so they apply from startup.

**Test:** unit tests of the buckets. On bbb, set a 1 MB/s download limit and check the measured rate stays within about 10% of it.

## 4. Remote control (RPC)

**Now:** the server starts with `--rpc`, but every command except `health` answers "queued" and does nothing (`start_rpc` in `crates/underpass/src/main.rs`). The access token is regenerated on every start, which breaks scripts. The spec (FR-58) says it is created once, kept, and shown in settings.

**Plan:**
- Pass commands to the engine through the same channel the window uses. Wait up to 2 s for the engine's reply, so callers get a real result:
  - `list`: id, name, state, progress, rates, peers.
  - `add` (file path or magnet), `start`, `pause`, `remove` (optionally deleting data), `verify`.
- Keep the token in the database: create it on first use and add a command-line option to regenerate it.
- Check that the 20 requests per second limit and loopback-only access are actually enforced (FR-59).

**Test:** an end-to-end script that drives a full bbb lifecycle over HTTP: add, list, pause, start, remove. It also checks that requests with a wrong token or too many per second are rejected.

## 5. Request timeouts (left over from step 3)

**Now:** a peer that unchokes us and then sends nothing keeps the blocks we asked it for until the connection idles out, after 2 minutes. Pieces stall during that time.

**Plan:**
- Note when each request was sent. If a peer has answered nothing for 20 s, take back its requests so other peers can fetch those blocks, and stop asking it for a while.
- Size each peer's request queue to its measured speed (between 4 and 64 requests) instead of a fixed 16.

**Test:** a simulated peer that never answers must not hold up a piece. Compare bbb timings before and after.

## 6. Non-blocking move across drives (left over from step 2)

**Now:** Set location to another drive copies the data on the engine thread, freezing the client for the whole copy.

**Plan:** copy and verify on a background thread, the same way the background check works. The torrent shows *Checking/moving* meanwhile, and if anything fails the data stays where it was.

**Test:** the existing move scenario, plus a check that the engine never stalls while a large file copies.

## Order

Parts 1 → 5 → 2 → 3 → 4 → 6.
- Stopped announces and request timeouts are small and fix visible problems.
- Choking comes before speed limits because limits work on the same upload path.
- RPC comes after limits so it can control everything else.
- The move is independent.

## Left for step 6

- **File priorities:** connect the existing selector code to the engine and the window (FR-12).
- **Settings dialog:** the spec requires one (FR-56); there is none yet.
- **Minimum seeding time:** stop seeding at whichever comes first, the ratio limit or the time limit (FR-11).
- **Full disk:** pause the affected torrents and show a disk error, instead of failing writes repeatedly (NFR-28).
- **µTP connections:** enable outbound, with their buffers counted in the memory budget.
- **Faster startup:** raise the 16-dial limit (`MAX_HALF_OPEN`) so dead peers on a big swarm are worked through faster.
