# Underpass

A small, native BitTorrent client for Windows, written in Rust. One window, one
executable, one database file. There is no web view and no bundled browser.

## Features

- `.torrent` files, magnet links and links to torrent files
- BitTorrent v1, v2 and hybrid torrents (BEP 52)
- TCP and µTP peers, with protocol encryption
- HTTP, HTTPS and UDP trackers, DHT, peer exchange and local discovery
- Automatic port mapping through UPnP and NAT-PMP
- Speed limits, overall and for each torrent; stop seeding at a ratio or after a time
- File and torrent priorities, and a choice of piece-picking orders
- Blocklists, limits per address, and bans for peers that send bad data
- Optional built-in WireGuard tunnel that keeps torrent traffic off your normal connection
- Folder rules, and an action to run when a download completes
- Runs from the notification area and can start with Windows
- Optional local HTTP API for scripts, off by default

## Install

Underpass needs 64-bit Windows 11, or Windows 10 22H2.

Download the setup program from the
[releases page](https://github.com/kushanp/Underpass/releases) and run it. It
installs for the current user and does not need administrator rights. Running a
newer setup program updates an existing installation; exit Underpass first from
its icon in the notification area.

Builds are not code-signed yet, so Windows may show a SmartScreen warning.
Compare the file's SHA-256 with `SHA256SUMS` in the release:

```powershell
Get-FileHash .\underpass-<version>-setup.exe
```

Your torrent list and settings are in `%LOCALAPPDATA%\Underpass`.

## Privacy

Underpass sends no telemetry. **Help > Check for updates** asks github.com for
the latest release when you choose it. **Help > Check for updates weekly** does
the same once a week, and is off until you turn it on. GitHub then sees your IP
address and the date of your Underpass version, and nothing else about you.
Underpass never downloads or installs an update by itself.

Using BitTorrent shows your IP address to trackers, the DHT and other peers.

## Build

You need Rust 1.98 or later with the MSVC toolchain, and the Windows SDK.

```powershell
cargo build --release
cargo test --workspace
```

`build-release.ps1` runs the checks and builds the portable folder and, when
[NSIS 3](https://nsis.sourceforge.io) is installed, the setup program.

To publish a release, run the **Release** workflow from the repository's Actions
page. It runs the checks, builds the files and makes a draft release tagged with
the program's version. Publishing the draft is what makes the update check offer
it.

Some tests use published `.torrent` files that are not in this repository. They
are skipped when the files are missing.

`REQUIREMENTS.md` describes what the program must do and how it is built.

## Licence

Copyright (C) 2026 kushanp

Underpass is free software: you can redistribute it and modify it under the
terms of the GNU Affero General Public License, version 3. It comes with no
warranty. See [LICENSE](LICENSE).

## Open-source software used

Underpass is built on the work of others, among them:

- [SQLite](https://sqlite.org) through [rusqlite](https://github.com/rusqlite/rusqlite), for the session
- [Tokio](https://tokio.rs), for networking
- [rustls](https://github.com/rustls/rustls) and [ring](https://github.com/briansmith/ring), for HTTPS
- [RustCrypto](https://github.com/RustCrypto), for hashing
- [BoringTun](https://github.com/cloudflare/boringtun) and [smoltcp](https://github.com/smoltcp-rs/smoltcp), for the WireGuard tunnel
- [windows-rs](https://github.com/microsoft/windows-rs), for the Windows API
- [Lucide](https://lucide.dev), for the icons
- [NSIS](https://nsis.sourceforge.io), for the setup program

[THIRD-PARTY-LICENSES.txt](THIRD-PARTY-LICENSES.txt) lists every component with
its licence. After changing dependencies, run `third-party-licenses.ps1` to
update it.
