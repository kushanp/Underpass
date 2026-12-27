use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use commands::Discovery;
use inbox::{Event, Waker, wake_engine};
use plugins::PluginHost;
use rpc::{rpc_secret, start_rpc};
use run_loop::{Engine, Publisher, persist_all, record_durable};
use settings::{apply_listen_port_setting, apply_tuning, load_tuning, rpc_plan};
use storage::add_magnet;
use torrent::{TorrentHandle, note_disk_failure, start_check, stored_data_ready};
use underpass_log::{Level, LogConfig};
use underpass_model::Command;
use underpass_store::Store;

/// The default listen port, reported in the status bar (FR-41).
const DEFAULT_LISTEN_PORT: u16 = 6881;

/// Read the value that follows a command-line flag (FR-62).
fn arg_value(args: &[String], flag: &str) -> Option<String> {
    let pos = args.iter().position(|a| a == flag)?;
    args.get(pos + 1).cloned()
}

/// Log a record that identifies a torrent by name.
///
/// At INFO and above the name is replaced by a stable placeholder; at DEBUG it
/// is printed in full, which is what makes a debug log useful (NFR-35).
fn log_torrent(level: Level, name: &str, message: std::fmt::Arguments<'_>) {
    underpass_log::global().log_sensitive(level, Some(name), None, message);
}

/// Log a record that identifies a peer by address, redacted the same way
/// (NFR-35).
fn log_peer(level: Level, addr: &str, message: std::fmt::Arguments<'_>) {
    underpass_log::global().log_sensitive(level, None, Some(addr), message);
}

/// Parse one line of the headless command language.
///
/// This is a test and scripting surface, not a second user interface: it lets
/// an integration test drive exactly the same commands the window sends, so
/// what is verified headless is what the UI does.
///
/// Accepted forms: `add <path>` (optionally `<path> <folder>`), `magnet <uri>`,
/// `start <id>`, `pause <id>`, `verify <id>`, `list`, `status`, `exit`.
fn parse_headless_command(input: &str) -> Option<Command> {
    let (verb, rest) = match input.split_once(char::is_whitespace) {
        Some((v, r)) => (v, r.trim()),
        None => (input, ""),
    };
    let id = |s: &str| s.parse::<i64>().ok();
    // A path may be followed by the folder to save into, which is how the
    // window's add flow names a directory the user chose (FR-5).
    let path_and_dir = |s: &str| match s.split_once(char::is_whitespace) {
        Some((path, dir)) if !dir.trim().is_empty() => {
            (path.trim().to_string(), Some(dir.trim().to_string()))
        }
        _ => (s.trim().to_string(), None),
    };
    Some(match verb {
        "add" if !rest.is_empty() => {
            let (path, download_dir) = path_and_dir(rest);
            if underpass_model::input::is_http_url(&path) {
                Command::AddTorrentUrl { url: path, download_dir }
            } else {
                Command::AddTorrent { path, download_dir }
            }
        }
        "magnet" if !rest.is_empty() => {
            let (uri, download_dir) = path_and_dir(rest);
            Command::AddMagnet { uri, download_dir }
        }
        "start" => match id(rest) {
            Some(i) => Command::Start(i),
            // With no id, start everything.
            None => Command::StartAll,
        },
        "pause" => match id(rest) {
            Some(i) => Command::Pause(i),
            None => Command::PauseAll,
        },
        "verify" => id(rest).map(Command::Reverify)?,
        // `limit <down> <up>` sets the global limits, `limit <id> <down>
        // <up>` one torrent's, in KiB/s; 0 is no limit (FR-9).
        "limit" => {
            let kib = |s: &str| s.parse::<u64>().ok().map(|k| (k > 0).then_some(k * 1024));
            let parts: Vec<&str> = rest.split_whitespace().collect();
            match parts.as_slice() {
                [down, up] => Command::SetGlobalLimits {
                    download: kib(down)?,
                    upload: kib(up)?,
                },
                [torrent, down, up] => Command::SetSpeedLimits {
                    id: id(torrent)?,
                    download: kib(down)?,
                    upload: kib(up)?,
                },
                _ => return None,
            }
        }
        "location" => {
            let (i, dir) = rest.split_once(char::is_whitespace)?;
            Command::SetLocation {
                id: i.parse().ok()?,
                dir: dir.trim().to_string(),
            }
        }
        // `encryption off|preferred|required`
        "encryption" => Command::SetEncryption(underpass_core::EncryptionMode::parse(rest)?),
        "exit" | "quit" => Command::ExitRequested,
        "list" | "status" => {
            // The engine reports these through the log, so there is no
            // separate command to send.
            underpass_log::info!("headless: {input}");
            return None;
        }
        _ => return None,
    })
}

/// Where the session database and log live (REQUIREMENTS.md §5.3).
fn data_dir() -> PathBuf {
    data_base().join(DATA_DIR_NAME)
}

/// The per-user folder that holds the data folder.
fn data_base() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

const DATA_DIR_NAME: &str = "Underpass";
/// The data folder's names under the project's former names, newest first.
const OLD_DATA_DIR_NAMES: [&str; 2] = ["Nym Torrent", "rTorrent Lite"];

/// Move the session saved under one of the project's old names to the new
/// folder.
///
/// Nothing happens when the new folder already has a session or there is no
/// old one. With two old sessions, the newer name's is moved. The move is a
/// single rename, so it happens whole or not at all. Windows refuses it while
/// an older build still has the database open, and the caller must then stop:
/// starting anyway would show an empty session.
fn adopt_old_data_dir(base: &Path) -> Result<(), String> {
    let new = base.join(DATA_DIR_NAME);
    let has_session = |dir: &Path| dir.join("session.db").exists();
    if has_session(&new) {
        return Ok(());
    }
    let Some(old) = OLD_DATA_DIR_NAMES.iter().map(|name| base.join(name)).find(|dir| has_session(dir)) else {
        return Ok(());
    };
    match std::fs::rename(&old, &new) {
        Ok(()) => Ok(()),
        // Another launch moved it first.
        Err(_) if has_session(&new) => Ok(()),
        Err(e) => Err(format!(
            "Could not move your saved session from\n{}\nto\n{}\n\n{e}\n\n\
             Close any older version that is still running, then start Underpass again.",
            old.display(),
            new.display()
        )),
    }
}

#[cfg(feature = "wireguard")]
mod adapter;
mod commands;
mod inbox;
mod picking;
mod plugins;
mod rpc;
mod run_loop;
mod secret;
mod settings;
mod storage;
mod torrent;
mod updates;

/// Point standard input, output, and error at the parent terminal.
///
/// A GUI-subsystem process has no console of its own, which is what keeps
/// Explorer from opening a second window. Modes that talk to a terminal
/// (`--no-ui`, `--plugins`, and a startup error) join the parent console
/// instead of allocating one. Handles the parent already passed in, such as
/// a pipe or a redirected file, stay as they are.
fn attach_parent_console() {
    use std::fs::OpenOptions;
    use std::os::windows::io::IntoRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
        STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    // SAFETY: this runs before any Rust stdin, stdout, or stderr use, and
    // those cache the handle from the first `GetStdHandle` call. The
    // `CONIN$` and `CONOUT$` handles are intentionally leaked so they stay
    // open for the rest of the process. Nothing here calls `AllocConsole`,
    // so a launch with no parent terminal gains no console window.
    unsafe {
        let slots = [
            (STD_INPUT_HANDLE, "CONIN$", true),
            (STD_OUTPUT_HANDLE, "CONOUT$", false),
            (STD_ERROR_HANDLE, "CONOUT$", false),
        ];
        if slots.iter().all(|(slot, _, _)| GetStdHandle(*slot).is_ok()) {
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            return;
        }
        for (slot, path, read) in slots {
            if GetStdHandle(slot).is_ok() {
                continue;
            }
            let mut options = OpenOptions::new();
            if read {
                options.read(true);
            } else {
                options.write(true);
            }
            let Ok(file) = options.open(path) else {
                continue;
            };
            let _ = SetStdHandle(slot, HANDLE(file.into_raw_handle()));
        }
    }
}

pub(crate) fn run() {
    // A panic in a worker is recorded once rather than vanishing (FR-50).
    std::panic::set_hook(Box::new(|info| {
        underpass_log::error!("panic: {info}");
        // The log is off until the user asks for it, so the message also goes
        // to stderr, where a console run still shows it.
        eprintln!("Underpass: panic: {info}");
    }));

    let args: Vec<String> = std::env::args().collect();
    // Only the terminal modes borrow a parent console. The windowed launch
    // must not attach, or closing that terminal would close the program.
    if args.iter().any(|a| a == "--no-ui" || a == "--plugins") {
        attach_parent_console();
    }
    // This comes before anything reads the session database.
    if let Err(e) = adopt_old_data_dir(&data_base()) {
        attach_parent_console();
        eprintln!("Underpass: {e}");
        if !args.iter().any(|a| a == "--no-ui" || a == "--plugins") {
            underpass_ui::show_startup_error(&e);
        }
        std::process::exit(1);
    }
    let registry = plugins::configured(&args).unwrap_or_else(|e| {
        attach_parent_console();
        eprintln!("Underpass: {e}");
        std::process::exit(2)
    });
    if args.iter().any(|arg| arg == "--plugins") {
        for (info, enabled) in registry.list() {
            println!(
                "{} {} {} {}",
                info.id,
                info.version,
                if enabled { "on" } else { "off" },
                info.name
            );
        }
        return;
    }
    let no_ui = args.iter().any(|a| a == "--no-ui");
    // `.torrent` files and magnet links named on the command line, which is
    // how Explorer and browsers hand them over.
    let to_open = items_to_open(&args);

    // One window per user. A second launch hands what it was asked to open to
    // the window already running and leaves, before it touches the database or
    // the log: two engines on one session would fight over both, and starting
    // the log deletes the previous one.
    let dir = data_dir();
    // `--tray` is how Windows starts it at sign-in: hidden, unless there is
    // something to open.
    let hidden = to_open.is_empty() && args.iter().any(|a| a == "--tray");
    if !no_ui && underpass_ui::forward_to_running(&dir.display().to_string(), &to_open, !hidden) {
        return;
    }

    // The window's Options > Enable logging is the normal way to enable the log; a
    // headless run has no window, so --log does the same for it.
    let log_requested = args.iter().any(|a| a == "--log");

    // The log is off unless asked for (FR-60). Enabling it writes DEBUG
    // detail, which is what makes a report useful, and each run starts by
    // deleting the previous log.
    underpass_log::init(
        dir.join("logs").join("underpass.log"),
        LogConfig {
            level: Level::Debug,
            enabled: log_requested,
            delete_existing: true,
            ..Default::default()
        },
    );
    underpass_log::startup!("Underpass starting; data dir {}", dir.display());
    // The hashing path is recorded at startup so a support bundle shows it
    // (NFR-18).
    underpass_log::startup!("sha-1 path: {}", underpass_hash::detect_sha1_path().as_str());
    underpass_log::startup!("sha-256 path: {}", underpass_hash::detect_sha256_path().as_str());

    // The DHT can be turned off for one run (FR-62, FR-35).
    // The peer sources the client may use. NFR-36 requires one setting to turn
    // external connectivity off, so `--no-dht`, `--no-lsd`, and `--no-upnp` are
    // read together and each has a `--no-*` counterpart for a single run
    // (FR-62).
    let pex = !args
        .iter()
        .any(|a| matches!(a.as_str(), "--no-pex" | "--no-external-connectivity"));
    // The RPC server is off unless the settings turn it on; --rpc and
    // --no-rpc override them for one run, as does --rpc-port (FR-57, C-8).
    let rpc_flag = if args.iter().any(|a| a == "--no-rpc") {
        Some(false)
    } else if args.iter().any(|a| a == "--rpc") {
        Some(true)
    } else {
        None
    };
    let rpc_port = arg_value(&args, "--rpc-port").and_then(|v| v.parse().ok());

    // Commands go up to the engine's inbox, snapshots down to the window. A
    // headless run has no window, so the engine gets no snapshot sender and
    // builds no snapshots: a channel nobody reads would grow for the whole
    // run.
    let inbox = inbox::inbox();
    let cmd_tx = inbox.0.commands();
    let (model_tx, model_rx) = underpass_model::snapshot::snapshot_slot();

    // Where the window was comes from the database, which the engine opens.
    let (placement_tx, placement_rx) = mpsc::sync_channel(1);

    let engine_thread = {
        let window = (!no_ui).then(|| (model_tx.clone(), placement_tx));
        let data = dir.clone();
        std::thread::Builder::new()
            .name("underpass-engine".into())
            .spawn(move || {
                engine_thread_main(data, inbox, window, pex, rpc_flag, rpc_port, registry)
            })
    };
    let engine_thread = match engine_thread {
        Ok(h) => h,
        Err(e) => {
            eprintln!("Underpass: cannot start the engine thread: {e}");
            std::process::exit(1);
        }
    };

    if no_ui {
        // A headless run: commands arrive as lines on stdin, so the client can
        // be driven and inspected without a window. This is what the
        // integration and soak tests use.
        underpass_log::startup!("running headless (--no-ui)");
        drop(model_tx);
        drop(model_rx);

        // `--exit-after <secs>` bounds a run that has no input to read.
        if let Some(secs) = arg_value(&args, "--exit-after") {
            let secs: u64 = secs.parse().unwrap_or(5);
            std::thread::sleep(Duration::from_secs(secs));
            let _ = cmd_tx.send(Command::ExitRequested);
        } else {
            use std::io::BufRead;
            let stdin = std::io::stdin();
            let mut line = String::new();
            loop {
                line.clear();
                match stdin.lock().read_line(&mut line) {
                    Ok(0) | Err(_) => break, // stdin closed
                    Ok(_) => {}
                }
                let input = line.trim();
                if input.is_empty() || input.starts_with('#') {
                    continue;
                }
                match parse_headless_command(input) {
                    Some(cmd) => {
                        if cmd == Command::ExitRequested {
                            let _ = cmd_tx.send(cmd);
                            break;
                        }
                        if cmd_tx.send(cmd).is_err() {
                            break;
                        }
                    }
                    None => {
                        println!("unknown command: {input}");
                    }
                }
            }
        }
        drop(cmd_tx);
        let _ = engine_thread.join();
        return;
    }

    underpass_log::startup!("opening the window");
    // No answer, as when the database cannot be opened, leaves the position
    // to Windows.
    let placement = placement_rx.recv_timeout(Duration::from_secs(3)).ok().flatten();
    let result = underpass_ui::run(model_rx, cmd_tx, to_open, &dir.display().to_string(), hidden, placement);
    if let Err(e) = &result {
        underpass_log::error!("the window failed: {e}");
    }
    // The engine thread ends on the window's exit command, or at its next
    // pass once the window has gone and a snapshot cannot be sent.
    drop(model_tx);
    if let Err(e) = engine_thread.join() {
        underpass_log::error!("the engine thread ended badly: {e:?}");
    }
    underpass_log::startup!("shut down cleanly");
}

/// The command-line arguments that name something to add: a `.torrent` file
/// or a magnet link. Flags, and the values that follow the flags that take
/// one, are skipped.
fn items_to_open(args: &[String]) -> Vec<String> {
    const VALUE_FLAGS: [&str; 11] = [
        "--encryption",
        "--rpc-port",
        "--exit-after",
        "--enable-plugin",
        "--disable-plugin",
        "--wireguard-adapter",
        "--wireguard-conf",
        "--wireguard-endpoint",
        "--wireguard-gateway",
        "--on-complete-move",
        "--on-complete-program",
    ];
    let mut out = Vec::new();
    let mut skip_next = false;
    for arg in args.iter().skip(1) {
        if std::mem::take(&mut skip_next) {
            continue;
        }
        if VALUE_FLAGS.contains(&arg.as_str()) {
            skip_next = true;
            continue;
        }
        let lower = arg.to_ascii_lowercase();
        if underpass_model::input::is_http_url(arg) || lower.starts_with("magnet:") || lower.ends_with(".torrent") {
            out.push(arg.clone());
        }
    }
    out
}

/// The engine thread: it owns the database, the disk, and every torrent.
fn engine_thread_main(
    data: PathBuf,
    (waker, inbox): (Waker, mpsc::Receiver<Event>),
    window: Option<(underpass_model::snapshot::SnapshotWriter, mpsc::SyncSender<Option<underpass_model::WindowPlacement>>)>,
    pex: bool,
    rpc_flag: Option<bool>,
    rpc_port: Option<u16>,
    registry: underpass_plugin::Registry,
) {
    let (model_tx, placement_tx) = window.unzip();
    let session_path = data.join("session.db");
    let store = match Store::open(&session_path) {
        Ok(s) => s,
        Err(e) => {
            underpass_log::error!("cannot open {}: {e}", session_path.display());
            eprintln!("Underpass: cannot open the session database: {e}");
            return;
        }
    };
    underpass_log::startup!("session database ready at {}", session_path.display());
    if let Some(tx) = placement_tx {
        let _ = tx.send(settings::saved_window_placement(&store));
    }
    // One thread hashes and writes finished pieces for every torrent, so the
    // engine thread never waits on the disk (§6.1). Every engine made from
    // here on uses it; it stops, after a last sync, when this function ends.
    // Everything that finishes off this thread wakes it (A2): dials and
    // inbound handshakes on the network runtime, disk answers, fetches,
    // announces and checks.
    inbox::install(&waker);
    let _disk = match underpass_disk::DiskWorker::spawn() {
        Ok(worker) => {
            worker.set_waker(Some(waker.as_fn()));
            worker.install_global();
            Some(worker)
        }
        Err(e) => {
            underpass_log::warn!("cannot start the disk thread; pieces are written on the engine thread: {e}");
            None
        }
    };
    apply_memory_settings(&store);
    // The settings every session and the listener share: encryption, the
    // fast extension, the listening port and the global limits.
    let config = underpass_engine::Config::shared();
    apply_encryption_setting(&store, &config);
    load_global_limits(&store, &config);
    apply_listen_port_setting(&store, &config);
    let (rpc_enabled, rpc_port) = rpc_plan(&store, rpc_flag, rpc_port);

    // Restore the session (FR-31).
    let stored = match store.list_torrents() {
        Ok(t) => t,
        Err(e) => {
            underpass_log::error!("cannot read the session: {e}");
            Vec::new()
        }
    };
    underpass_log::startup!("{} torrent(s) in the session", stored.len());

    let mut engines: Vec<TorrentHandle> = Vec::new();
    for t in &stored {
        match TorrentHandle::restore(&store, t, &data, &config) {
            Ok(mut h) => {
                underpass_log::startup!(
                    "torrent {} restored: {}/{} pieces",
                    t.id,
                    h.completed_pieces(),
                    h.piece_count
                );
                // An unclean shutdown means the last writes may be partial,
                // so the data is re-verified before the torrent runs again
                // (NFR-22). It runs in the background: inline, a large
                // torrent held up the whole start.
                if !t.clean_shutdown {
                    underpass_log::warn!("torrent {} ended uncleanly; verifying", t.id);
                    start_check(&mut h);
                } else if let Err(reason) = stored_data_ready(&mut h) {
                    // Files removed while underpass was closed must not be advertised.
                    // An unclean shutdown still re-verifies, which marks the
                    // missing pieces so they can be downloaded again.
                    note_disk_failure(&mut h, &store, reason);
                }
                engines.push(h);
            }
            Err(e) => underpass_log::warn!("torrent {} could not be restored: {e}", t.id),
        }
    }

    // Magnets whose metadata had not arrived come back from their saved links
    // and pick up the exchange where any peer can serve it (FR-2, FR-21).
    match store.list_magnets() {
        Ok(saved) => {
            for (i, (row, uri, dir, auto_dir)) in saved.into_iter().enumerate() {
                match underpass_core::torrent::parse_magnet(&uri) {
                    Ok(magnet) => add_magnet(
                        magnet,
                        &uri,
                        &mut engines,
                        &store,
                        &config,
                        -(i as i64) - 1,
                        Some(dir),
                        auto_dir,
                        Some(row),
                        None,
                    ),
                    Err(e) => {
                        underpass_log::warn!("a saved magnet no longer parses ({e}); dropping it");
                        let _ = store.remove_magnet(row);
                    }
                }
            }
        }
        Err(e) => underpass_log::warn!("cannot read the saved magnets: {e}"),
    }

    // From here until a clean exit, the session counts as running. A crash
    // leaves this `false`, which is what makes the next start re-verify
    // every piece marked present (NFR-22). It used to stay `true` forever
    // after the first clean exit, so a crash was never noticed.
    if let Err(e) = store.set_clean_shutdown(false) {
        underpass_log::warn!("cannot mark the session as running: {e}");
    }

    let mut plugins = PluginHost::new(registry);
    // Only a plugin that fails closed (a VPN) stops the start; any other that
    // fails is turned off and named in a notice.
    if let Err(e) = plugins.init(&engines, &store, &Publisher::new(model_tx.as_ref(), config.clone())) {
        report_failure(format!("Plugin initialisation failed: {e}"));
        plugins.shutdown(&engines, &store, &Publisher::new(model_tx.as_ref(), config.clone()));
        shut_down(&mut engines, &store);
        return;
    }
    // The one place the network stack is chosen: a plugin's (a VPN), else the
    // system's. Every torrent socket is opened after this.
    if underpass_net::used_before_install() {
        underpass_log::warn!("the network was used before its stack was installed");
    }
    let stack = plugins
        .registry
        .net_stack()
        .unwrap_or_else(|| Arc::new(underpass_net::OsStack));
    if let Err(e) = underpass_net::install(stack) {
        report_failure(format!("The network could not be set up: {e}"));
        plugins.shutdown(&engines, &store, &Publisher::new(model_tx.as_ref(), config.clone()));
        shut_down(&mut engines, &store);
        return;
    }
    // The embedded VPN is pumped on the network runtime.
    underpass_engine::net::spawn_stack_pump();
    let discovery = Discovery::new(&plugins.registry, pex, &config);
    // The RPC server is off unless asked for, so the default install listens
    // on no TCP port at all (C-8, FR-57).
    if rpc_enabled {
        let renew = std::env::args().any(|a| a == "--rpc-new-token");
        let node_id = discovery
            .sources
            .iter()
            .find_map(|source| source.node_id())
            .unwrap_or_default();
        match rpc_secret(&store, renew)
            .and_then(|secret| start_rpc(rpc_port, node_id, secret, waker.clone()))
        {
            Some(port) => underpass_log::startup!("RPC listening on 127.0.0.1:{port}"),
            None => underpass_log::error!("the RPC server could not start"),
        }
    } else {
        underpass_log::startup!("RPC disabled");
    }

    Engine::new(engines, store, model_tx.as_ref(), discovery, plugins, inbox, waker, config).run();
}

/// This host's private IPv4 address and its default gateway (FR-23).
/// RFC 6886 §3 says NAT-PMP requests go to the default gateway, because that is
/// the device actually forwarding this host's packets. The address is found by
/// connecting a UDP socket to an off-link address, which makes the OS pick the
/// interface it would use to reach the internet without sending anything; the
/// local end of that socket is this host's outbound address.
fn local_network() -> (SocketAddr, std::net::Ipv4Addr) {
    let ip = match underpass_net::udp_bind((std::net::Ipv4Addr::UNSPECIFIED, 0).into()).and_then(|s| {
        // A datagram to a documentation address is not actually sent.
        s.connect("192.0.2.1:9")?;
        s.local_addr()
    }) {
        Ok(addr) => match addr.ip() {
            std::net::IpAddr::V4(v4) => v4,
            std::net::IpAddr::V6(v6) => v6
                .to_ipv4_mapped()
                .unwrap_or(std::net::Ipv4Addr::UNSPECIFIED),
        },
        Err(e) => {
            underpass_log::warn!("cannot determine the local address: {e}");
            std::net::Ipv4Addr::UNSPECIFIED
        }
    };

    // RFC 6886's own port, so the gateway is where the protocol expects it.
    let mut gateway =
        SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, underpass_nat::pmp::GATEWAY_PORT));
    match default_gateway() {
        // A gateway on the same subnet as this host is the only one that can be
        // the device forwarding its traffic, so anything else is discarded.
        // The subnet is the interface's own on-link prefix; when it cannot be
        // read, a /24 is assumed, which is the narrowest common LAN.
        Some((g, prefix)) if same_subnet(g, ip, prefix.unwrap_or(24)) => {
            gateway = SocketAddr::from((g, underpass_nat::pmp::GATEWAY_PORT));
        }
        Some((g, _)) => underpass_log::warn!(
            "the default gateway {g} is not on this host's network; port mapping will be skipped"
        ),
        None => underpass_log::info!("no default gateway found; NAT-PMP will not be attempted"),
    }
    (gateway, ip)
}

/// True when two addresses are on the same on-link subnet, given its prefix
/// length, and that subnet is private (RFC 1918): a NAT gateway worth asking
/// for a mapping sits on the host's own segment of a private network.
///
/// A prefix of 0 or over 32 names no usable subnet, so it never matches.
fn same_subnet(a: std::net::Ipv4Addr, b: std::net::Ipv4Addr, prefix: u8) -> bool {
    if prefix == 0 || prefix > 32 || !a.is_private() || !b.is_private() {
        return false;
    }
    let mask = u32::MAX << (32 - u32::from(prefix));
    u32::from(a) & mask == u32::from(b) & mask
}

/// The default gateway, read from the routing table.
///
/// `GetBestRoute2` answers for a destination rather than the route table being
/// walked, so it returns the gateway this host would actually use and handles
/// multiple interfaces and route metrics correctly. RFC 6886 §9.8 is a whole
/// section on clients that map through a gateway which is not the on-path one
/// and so never receive a single inbound packet, which is why this resolves the
/// real route rather than assuming.
///
/// With the gateway comes the on-link prefix length of the source address the
/// route uses, when it can be read: that is the subnet the gateway must be on.
///
/// This is one `unsafe` block outside `underpass-engine`, confined here with a SAFETY
/// comment (NFR-45).
fn default_gateway() -> Option<(std::net::Ipv4Addr, Option<u8>)> {
    use windows::Win32::Foundation::WIN32_ERROR;
    use windows::Win32::NetworkManagement::IpHelper::{
        GetBestRoute2, GetUnicastIpAddressEntry, MIB_IPFORWARD_ROW2, MIB_UNICASTIPADDRESS_ROW,
    };
    use windows::Win32::Networking::WinSock::AF_INET;

    let dst = std::net::Ipv4Addr::new(192, 0, 2, 1);
    let mut row = MIB_IPFORWARD_ROW2::default();
    let dst_addr = sockaddr_inet(dst);
    let mut best_source = sockaddr_inet(std::net::Ipv4Addr::UNSPECIFIED);

    // SAFETY: `row`, `dst_addr`, and `best_source` are all live, correctly sized
    // locals, and every pointer passed is to one of them. The source address is
    // deliberately null so the call picks the outgoing interface itself: a
    // loopback source names no interface and fails with ERROR_INVALID_NETWORKID.
    let status = unsafe { GetBestRoute2(None, 0, None, &dst_addr, 0, &mut row, &mut best_source) };
    if status != WIN32_ERROR(0) {
        underpass_log::debug!("GetBestRoute2 returned {status:?}");
        return None;
    }
    // The next hop is a `SOCKADDR_INET` whose union is big enough to hold either
    // family, so the family field decides which half is meaningful.
    // SAFETY: `row` is a live local the call above filled in, and the field
    // being read is a plain integer rather than a union member.
    let family = unsafe { row.NextHop.si_family };
    if family != AF_INET {
        return None;
    }
    // SAFETY: the address family was just checked to be IPv4, so the union's
    // IPv4 field is the populated one and reading it is in bounds.
    let addr = unsafe { row.NextHop.Ipv4.sin_addr.S_un.S_addr };
    // `S_addr` is a `u32` holding the four octets in network order, which on a
    // little-endian host is the reverse of the octet order, so the byte swap is
    // what turns it back into 192.0.2.1 rather than 1.2.0.192.
    let gateway = std::net::Ipv4Addr::from(addr.swap_bytes());

    // The source address the route chose, on the route's interface, carries
    // the on-link prefix length.
    let mut unicast = MIB_UNICASTIPADDRESS_ROW {
        InterfaceLuid: row.InterfaceLuid,
        InterfaceIndex: row.InterfaceIndex,
        Address: best_source,
        ..Default::default()
    };
    // SAFETY: `unicast` is a live, correctly sized local; the call reads the
    // interface and address fields set above and fills in the rest.
    let status = unsafe { GetUnicastIpAddressEntry(&mut unicast) };
    let prefix = if status == WIN32_ERROR(0) {
        Some(unicast.OnLinkPrefixLength)
    } else {
        underpass_log::debug!("GetUnicastIpAddressEntry returned {status:?}");
        None
    };
    Some((gateway, prefix))
}

/// A `SOCKADDR_INET` naming `addr` on port 0.
fn sockaddr_inet(addr: std::net::Ipv4Addr) -> windows::Win32::Networking::WinSock::SOCKADDR_INET {
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_INET};
    let mut s = SOCKADDR_INET::default();
    s.si_family = AF_INET;
    s.Ipv4.sin_port = 0u16.to_be();
    s.Ipv4.sin_addr.S_un.S_addr = u32::from_be_bytes(addr.octets());
    s
}

/// The engine's main loop: service commands, tick, publish (FR-43).
/// Failures of the user's own actions, waiting to be shown in the window
/// (FR-50). Only failures that would otherwise leave no trace go here: an add
/// that produced no row, a link that could not be read, data that could not be
/// deleted or moved. A torrent that fails on its own shows that in its row, in
/// red with its reason, so it does not also raise a dialog.
static FAILURES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Report a failed action: it goes to the log as an error and to the window as
/// a dialog (FR-50).
fn report_failure(message: String) {
    underpass_log::error!("{message}");
    if let Ok(mut queue) = FAILURES.lock() {
        queue.push(message);
    }
}

/// Warn when a torrent's remaining data does not fit in the free space of
/// its drive (FR-63). Files are sparse, so nothing is reserved up front:
/// without this the first sign would be "disk full" halfway through.
///
/// Called when a torrent is added and when its file selection grows, before
/// the next tick starts any download.
fn warn_if_short_of_space(h: &TorrentHandle) {
    let needed = h.session.engine.bytes_left_to_write();
    if needed == 0 {
        return;
    }
    let Some(free) = h.session.engine.free_space() else {
        return;
    };
    if needed <= free {
        return;
    }
    let human = underpass_model::view::TorrentRow::human_bytes;
    let message = format!(
        "\"{}\" needs {} more, but only {} is free on the drive holding {}. It stops with \"disk full\" if the drive fills; free some space or choose another folder.",
        h.name,
        human(needed),
        human(free),
        h.download_dir
    );
    underpass_log::warn!("{message}");
    if let Ok(mut queue) = FAILURES.lock() {
        queue.push(message);
    }
}

/// Setting: the folder the last add saved into, suggested by the next add.
const SETTING_LAST_DOWNLOAD_DIR: &str = "ui.last_download_dir";
/// Setting: the folder every add saves into without asking; empty asks.
const SETTING_DEFAULT_DOWNLOAD_DIR: &str = "ui.default_download_dir";

/// Setting: the block pool ceiling in bytes (§7, NFR-6), one of the advanced
/// values ([`underpass_core::tuning`]).
const SETTING_BLOCK_POOL: &str = underpass_core::tuning::BLOCK_POOL.key;
/// Setting: the most connections across every torrent (NFR-3, NFR-7).
const SETTING_CONNECTIONS: &str = "memory.max_connections";

/// Setting: how peer connections use protocol encryption.
const SETTING_ENCRYPTION: &str = "net.encryption";

/// Apply the saved encryption mode. `--encryption <mode>` overrides it for
/// this run without saving (FR-62).
fn apply_encryption_setting(store: &Store, config: &underpass_engine::Config) {
    use underpass_core::EncryptionMode;
    let saved = store
        .setting_str(SETTING_ENCRYPTION)
        .ok()
        .flatten()
        .and_then(|s| EncryptionMode::parse(&s));
    let args: Vec<String> = std::env::args().collect();
    let once = arg_value(&args, "--encryption").and_then(|v| {
        let mode = EncryptionMode::parse(&v);
        if mode.is_none() {
            underpass_log::warn!("--encryption {v} is not off, preferred or required; ignored");
        }
        mode
    });
    let mode = once.or(saved).unwrap_or_default();
    config.set_encryption(mode);
    underpass_log::startup!("protocol encryption: {}", mode.as_str());
}

/// Save and apply the encryption mode chosen in the window. Connections
/// already up keep what they negotiated.
fn set_encryption(store: &Store, config: &underpass_engine::Config, mode: underpass_core::EncryptionMode) {
    if let Err(e) = store.set_setting_str(SETTING_ENCRYPTION, mode.as_str()) {
        underpass_log::warn!("could not save the encryption setting: {e}");
    }
    config.set_encryption(mode);
    underpass_log::info!("protocol encryption set to {}", mode.as_str());
}

/// Size the memory pools and the other advanced values from the settings
/// (NFR-6). An unset value keeps its default; one out of bounds is held to
/// them.
fn apply_memory_settings(store: &Store) {
    use underpass_budget::Pool;
    let budget = underpass_budget::current();
    if let Ok(Some(v)) = store.setting_u64(SETTING_CONNECTIONS) {
        budget.set_limit(Pool::Connections, v);
    }
    apply_tuning(&load_tuning(store));
    underpass_log::startup!(
        "memory: block pool {} MiB, peer buffers {} MiB, {} connections",
        budget.limit(Pool::Blocks) >> 20,
        budget.limit(Pool::PeerBuffers) >> 20,
        budget.limit(Pool::Connections)
    );
    let (every, bytes) = underpass_disk::worker::sync_policy();
    underpass_log::startup!(
        "tuning: send buffer {} KiB per peer, {} connection attempts per torrent, peers over {}, disk sync every {} s or {} MiB",
        underpass_engine::link::send_buffer() >> 10,
        underpass_engine::session::max_half_open(),
        underpass_engine::udp::mode_name(),
        every.as_secs(),
        bytes >> 20
    );
}

/// Let go of what a stopped torrent no longer needs: its peer connections,
/// with their buffers and budget slots, and its open files (NFR-5).
///
/// A paused torrent is not ticked, so its connections were never read,
/// written, or timed out: each kept its buffers, a connection slot, and a
/// socket for as long as the torrent stayed paused.
///
/// Its trackers are told it stopped, so they stop handing out our address.
fn release_idle_torrent(h: &mut TorrentHandle) {
    if let Some(stop) = stop_announce(h) {
        send_stop_in_background(h.name.clone(), stop);
    }
    h.session.close_all();
    h.store.close_all();
}

/// The `stopped` announce for a torrent that is going away, or `None` when no
/// tracker has heard from it since it last started (BEP 3).
///
/// Its next announce, if it starts again, is a `started` one. An announcer
/// that is away on the network pool is dealt with when it comes back
/// ([`collect_announces`]).
fn stop_announce(h: &mut TorrentHandle) -> Option<Box<dyn underpass_plugin::StopAnnounce>> {
    h.announced_once = false;
    let counters = h.session.engine.counters();
    let left = bytes_left(h);
    h.announcer
        .as_mut()?
        .stop(counters.uploaded, counters.downloaded, left)
}

/// Give a torrent's announcer the torrent's tracker list, telling any tracker
/// that is no longer in it that the torrent stopped (BEP 3).
fn sync_trackers(h: &TorrentHandle, announcer: &mut dyn underpass_plugin::TrackerSource) {
    let counters = h.session.engine.counters();
    let stop = announcer.set_trackers(h.trackers.clone(), counters.uploaded, counters.downloaded, bytes_left(h));
    if let Some(stop) = stop {
        send_stop_in_background(h.name.clone(), stop);
    }
}

/// Send a `stopped` announce on the network pool, so a pause never waits on a
/// tracker.
fn send_stop_in_background(name: String, stop: Box<dyn underpass_plugin::StopAnnounce>) {
    let job = move || {
        let acked = stop.send();
        log_torrent(
            Level::Info,
            &name,
            format_args!("told {acked} of {} tracker(s) it stopped", stop.count()),
        );
    };
    if let Err(job) = underpass_engine::net::spawn_blocking(job) {
        drop(job);
        underpass_log::warn!("blocking pool unavailable for stopped announce");
    }
}

/// How long an exit waits for trackers to hear that every torrent stopped,
/// within the spec's 3 s shutdown (§ shutdown sequence).
const EXIT_STOP_WAIT: Duration = Duration::from_secs(2);

/// Tell the trackers of every torrent that it stopped, on threads of their
/// own, and return a receiver that hears from each as it finishes.
fn send_exit_stops(engines: &mut [TorrentHandle]) -> (mpsc::Receiver<()>, usize) {
    let (tx, rx) = mpsc::channel();
    let mut sent = 0;
    for h in engines.iter_mut() {
        let Some(stop) = stop_announce(h) else {
            continue;
        };
        sent += 1;
        let tx = tx.clone();
        let name = h.name.clone();
        let spawned = underpass_engine::net::spawn_blocking(move || {
            let acked = stop.send();
            log_torrent(
                Level::Info,
                &name,
                format_args!("told {acked} of {} tracker(s) it stopped", stop.count()),
            );
            let _ = tx.send(());
        });
        if spawned.is_err() {
            sent -= 1;
        }
    }
    (rx, sent)
}

/// Wait for the exit's `stopped` announces, but no longer than
/// [`EXIT_STOP_WAIT`] from `since`: a tracker that is down must not hold the
/// exit.
fn wait_for_exit_stops(rx: mpsc::Receiver<()>, mut pending: usize, since: Instant) {
    let deadline = since + EXIT_STOP_WAIT;
    while pending > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if underpass_net::stack().embedded() && !left.is_zero() {
            underpass_net::stack().pump();
            match rx.recv_timeout(left.min(Duration::from_millis(2))) {
                Ok(()) => pending -= 1,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            continue;
        }
        if left.is_zero() || rx.recv_timeout(left).is_err() {
            underpass_log::info!("exit: {pending} torrent(s) still telling their trackers; not waiting");
            return;
        }
        pending -= 1;
    }
}

/// Everything an exit does: tell the trackers, flush the database, and mark
/// the session as closed cleanly.
///
/// The announces go out first and run while the database is flushed, so the
/// wait for them usually costs nothing extra.
fn shut_down(engines: &mut [TorrentHandle], store: &Store) {
    /// How much of the 3 s exit (NFR-29) the disk worker may take.
    const EXIT_DISK_SETTLE: Duration = Duration::from_secs(2);
    let since = Instant::now();
    let (stops, pending) = send_exit_stops(engines);
    // The disk worker finishes and syncs what it holds, and those pieces are
    // recorded, before the session is marked clean. If that does not fit in
    // the exit deadline (NFR-29) the session stays unclean, and the next
    // start re-verifies (NFR-22).
    let settle_by = since + EXIT_DISK_SETTLE;
    let mut settled = true;
    for h in engines.iter_mut() {
        let left = settle_by.saturating_duration_since(Instant::now());
        settled &= h.session.engine.settle_disk(left);
        h.session.close_all();
        record_durable(h, store);
    }
    if !settled {
        underpass_log::warn!("the disk did not finish in time; the next start re-verifies");
    }
    persist_all(engines, store, settled);
    let _ = store.checkpoint();
    wait_for_exit_stops(stops, pending, since);
    underpass_log::info!("exit took {} ms", since.elapsed().as_millis());
}

/// The global download limit in bytes per second; absent or 0 is none (FR-9).
const SETTING_GLOBAL_DOWN: &str = "limits.global_download_bytes";
/// The global upload limit in bytes per second; absent or 0 is none (FR-9).
const SETTING_GLOBAL_UP: &str = "limits.global_upload_bytes";

/// Load the global limits saved in the settings, so they apply from startup.
fn load_global_limits(store: &Store, config: &underpass_engine::Config) {
    let read = |key| store.setting_u64(key).ok().flatten().filter(|v| *v > 0);
    let (down, up) = (read(SETTING_GLOBAL_DOWN), read(SETTING_GLOBAL_UP));
    config.limits().set(down, up);
    if down.is_some() || up.is_some() {
        underpass_log::info!(
            "global limits: download {}, upload {}",
            describe_limit(down),
            describe_limit(up)
        );
    }
}

/// A limit for the log: "1024 KiB/s" or "none".
fn describe_limit(limit: Option<u64>) -> String {
    limit.map_or_else(|| "none".to_string(), |b| format!("{} KiB/s", b / 1024))
}

/// A session for one torrent, drawing on the global limits (FR-9).
fn new_session(
    engine: underpass_engine::TorrentEngine,
    config: &Arc<underpass_engine::Config>,
) -> underpass_engine::Session {
    let mut session = underpass_engine::Session::new(engine, session_config(config), client_id());
    session.share(config.clone());
    session
}

/// The connection settings every torrent uses (FR-26, FR-13).
fn session_config(config: &underpass_engine::Config) -> underpass_engine::SessionConfig {
    underpass_engine::SessionConfig {
        listen_port: config.listen_port(),
        idle_timeout: std::time::Duration::from_secs(120),
        max_connections: 50,
        ratio_limit: None,
    }
}

/// Build an announcer for a torrent, from the trackers it lists (FR-20).
///
/// The tiers are taken from `announce-list` so the primary tracker is tried
/// before the fallbacks (NFR-20).
fn tracker_urls(torrent: &underpass_core::Torrent) -> Vec<(String, usize)> {
    let mut trackers: Vec<(String, usize)> = Vec::new();
    if let Some(ref url) = torrent.announce {
        trackers.push((url.clone(), 0));
    }
    for (tier, urls) in torrent.announce_list.iter().enumerate() {
        for url in urls {
            trackers.push((url.clone(), tier + 1));
        }
    }
    trackers
}

/// A tracker announce that finished on the network pool, with the announcer
/// handed back to its torrent.
struct AnnounceDone {
    /// The torrent's [`TorrentHandle::key`], which survives a magnet's id
    /// changing when its metadata lands.
    key: u64,
    announcer: Box<dyn underpass_plugin::TrackerSource>,
    found: Vec<String>,
    ok_before: u64,
    network_revision: u64,
}

/// A process-unique key for a torrent handle.
fn next_handle_key() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Start an announce for every torrent whose schedule says it is due
/// (FR-20, NFR-20).
///
/// An announce blocks on HTTP, or on BEP 15's UDP retry budget, for seconds
/// at a time, so it runs on the network pool: done here it froze every peer
/// connection and the window's rows until the slowest tracker gave up. The
/// torrent's announcer travels with the job and comes back through `done`
/// ([`collect_announces`]); while it is away the torrent simply has none.
fn announce_due(
    engines: &mut [TorrentHandle],
    elapsed_secs: u64,
    done: &mpsc::Sender<AnnounceDone>,
) {
    for h in engines.iter_mut() {
        // Only a running torrent announces, and only one that has trackers
        // and no announce already under way.
        // A finished torrent still announces: that is how a seed is found.
        // Skipping `done` torrents meant a restored seed was never announced.
        if h.paused() {
            continue;
        }
        let Some(announcer) = h.announcer.as_mut() else {
            continue;
        };
        if !announcer.due(elapsed_secs) {
            continue;
        }
        let counters = h.session.engine.counters();
        // `started` is only for the first announce, and `completed` is sent
        // once when the download finishes (BEP 3). Repeating `started` makes
        // trackers treat every re-announce as a new download.
        let event = if !h.announced_once {
            underpass_plugin::AnnounceEvent::Started
        } else if h.completed_unannounced {
            h.completed_unannounced = false;
            underpass_plugin::AnnounceEvent::Completed
        } else {
            underpass_plugin::AnnounceEvent::None
        };
        let left = bytes_left(h);
        let Some(mut announcer) = h.announcer.take() else {
            continue;
        };
        h.tracker_batch = announcer.tracker_statuses();
        announcer.set_progress(counters.uploaded, counters.downloaded, left, event);
        let key = h.key;
        let tx = done.clone();
        let network_revision = underpass_net::stack().revision();
        let job = move || {
            let ok_before = announcer.counters().0;
            let found = announcer.announce();
            let _ = tx.send(AnnounceDone {
                key,
                announcer,
                found,
                ok_before,
                network_revision,
            });
            wake_engine();
        };
        // Without the pool the announce still has to happen, so it runs here
        // as it used to; its result arrives through the same channel.
        if let Err(job) = underpass_engine::net::spawn_blocking(job) {
            job();
        }
    }
}

/// The bytes this torrent still lacks, which is what a tracker's `left` means.
///
/// It is counted from the verified pieces, not from bytes transferred this
/// session: the transfer counter starts at zero on every launch, so a resumed
/// torrent used to claim it needed everything.
fn bytes_left(h: &TorrentHandle) -> u64 {
    // A magnet has no length yet. Advertising `left=0` marks us as a seed,
    // and other seeds will not upload to us.
    if h.total_length == 0 {
        return 1;
    }
    let geometry = h.store.geometry();
    h.session
        .engine
        .stored()
        .iter()
        .enumerate()
        .filter(|(_, have)| !**have)
        .map(|(i, _)| u64::from(geometry.piece_size(i as u32)))
        .sum()
}

/// Hand finished announces back to their torrents, folding the returned peers
/// into each torrent's pool (FR-20, FR-25).
fn collect_announces(engines: &mut [TorrentHandle], done: &mpsc::Receiver<AnnounceDone>) {
    while let Ok(result) = done.try_recv() {
        if result.network_revision != underpass_net::stack().revision() {
            continue;
        }
        let mut announcer = result.announcer;
        // A torrent removed while its announce was out has nowhere to go, but
        // the trackers that just answered now hold our address.
        let Some(h) = engines.iter_mut().find(|h| h.key == result.key) else {
            if let Some(stop) = announcer.stop(0, 0, 0) {
                send_stop_in_background("removed torrent".into(), stop);
            }
            continue;
        };
        h.tracker_batch.clear();
        // The list may have been edited while the announce was out.
        sync_trackers(h, announcer.as_mut());
        // Likewise for one paused while it was out: its stop found no
        // announcer to send from.
        if h.paused() {
            h.announcer = Some(announcer);
            if let Some(stop) = stop_announce(h) {
                send_stop_in_background(h.name.clone(), stop);
            }
            continue;
        }
        if announcer.counters().0 > result.ok_before {
            h.announced_once = true;
        }
        if result.found.is_empty() {
            let c = announcer.counters();
            log_torrent(
                Level::Info,
                &h.name,
                format_args!("tracker returned no peers (ok {}, failed {})", c.0, c.1),
            );
        } else {
            log_torrent(
                Level::Info,
                &h.name,
                format_args!("tracker returned {} peer(s)", result.found.len()),
            );
            for peer in &result.found {
                if let Ok(addr) = peer.parse::<std::net::SocketAddr>() {
                    h.session.add_discovered_peer(addr);
                }
            }
        }
        h.announcer = Some(announcer);
    }
}

/// The client's stable 20-byte peer id (FR-27).
fn client_id() -> [u8; 20] {
    use std::sync::OnceLock;
    static ID: OnceLock<[u8; 20]> = OnceLock::new();
    *ID.get_or_init(|| underpass_engine::make_client_id("-UP0100-"))
}

/// This process's live thread count, for the status bar (NFR-13).
fn thread_count() -> u32 {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;

    // SAFETY: the snapshot handle is closed on every path, the entry buffer is
    // sized from the API contract, and only entries whose owner is this
    // process are counted.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) else {
            return 0;
        };
        let me = GetCurrentProcessId();
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut count = 0;
        // The snapshot spans every process, so entries are filtered by owner.
        if Thread32First(snapshot, &mut entry).is_ok() {
            loop {
                if entry.th32OwnerProcessID == me {
                    count += 1;
                }
                if Thread32Next(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        count
    }
}

/// The process's private working set, for the status bar (§5.4).
fn process_private_bytes() -> u64 {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: the counter struct is fully initialised before the call, and
    // GetCurrentProcess returns a pseudo-handle that is safe to close once.
    unsafe {
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        let handle = GetCurrentProcess();
        let ok = GetProcessMemoryInfo(
            handle,
            &mut counters,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if ok {
            // PagefileUsage is the process's private commit, which is the
            // figure the spec's "private bytes" target refers to (NFR-2).
            counters.PagefileUsage as u64
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    fn ip(s: &str) -> std::net::Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn a_gateway_on_a_ten_network_matches_by_its_prefix() {
        assert!(super::same_subnet(ip("10.1.2.1"), ip("10.1.2.40"), 24));
        assert!(super::same_subnet(ip("10.0.0.1"), ip("10.200.3.4"), 8));
        assert!(!super::same_subnet(ip("10.1.3.1"), ip("10.1.2.40"), 24));
    }

    #[test]
    fn a_gateway_in_172_16_matches_on_the_subnet_not_the_last_octet() {
        // The old check compared the last octet, so a .1 gateway never
        // matched a .23 host on the same /24.
        assert!(super::same_subnet(ip("172.20.5.1"), ip("172.20.5.23"), 24));
        assert!(super::same_subnet(ip("172.20.0.1"), ip("172.20.9.23"), 16));
        assert!(!super::same_subnet(ip("172.21.5.1"), ip("172.20.5.23"), 16));
        assert!(super::same_subnet(ip("172.16.0.1"), ip("172.31.255.2"), 12));
    }

    #[test]
    fn a_gateway_in_192_168_matches_by_its_prefix() {
        assert!(super::same_subnet(ip("192.168.1.1"), ip("192.168.1.77"), 24));
        assert!(!super::same_subnet(ip("192.168.0.1"), ip("192.168.1.77"), 24));
        assert!(super::same_subnet(ip("192.168.0.1"), ip("192.168.1.77"), 23));
    }

    #[test]
    fn a_public_address_or_a_useless_prefix_never_matches() {
        assert!(!super::same_subnet(ip("8.8.8.1"), ip("8.8.8.8"), 24));
        assert!(!super::same_subnet(ip("192.168.1.1"), ip("8.8.8.8"), 0));
        assert!(!super::same_subnet(ip("192.168.1.1"), ip("192.168.1.2"), 0));
        assert!(!super::same_subnet(ip("192.168.1.1"), ip("192.168.1.2"), 33));
        assert!(super::same_subnet(ip("192.168.1.1"), ip("192.168.1.1"), 32));
    }

    /// A fresh scratch folder holding `files`, each with its own name as
    /// its contents.
    fn folder_with(tag: &str, files: &[&str]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("underpass-move-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in files {
            let path = root.join(f);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, f.as_bytes()).unwrap();
        }
        root
    }

    #[test]
    fn a_session_saved_under_the_old_name_is_moved_once() {
        let base = folder_with("adopt", &["rTorrent Lite/session.db", "rTorrent Lite/piece-cache/x"]);
        super::adopt_old_data_dir(&base).unwrap();
        assert!(!base.join("rTorrent Lite").exists());
        assert!(base.join("Underpass/session.db").exists());
        assert!(base.join("Underpass/piece-cache/x").exists());
        // A session under the new name is never replaced by an old one.
        std::fs::create_dir_all(base.join("rTorrent Lite")).unwrap();
        std::fs::write(base.join("rTorrent Lite/session.db"), b"stale").unwrap();
        super::adopt_old_data_dir(&base).unwrap();
        assert_ne!(std::fs::read(base.join("Underpass/session.db")).unwrap(), b"stale");
        assert!(base.join("rTorrent Lite/session.db").exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_newer_of_two_old_sessions_is_the_one_moved() {
        let base = folder_with("adopt-two", &["Nym Torrent/session.db", "rTorrent Lite/session.db"]);
        super::adopt_old_data_dir(&base).unwrap();
        assert_eq!(std::fs::read(base.join("Underpass/session.db")).unwrap(), b"Nym Torrent/session.db");
        assert!(!base.join("Nym Torrent").exists());
        assert!(base.join("rTorrent Lite/session.db").exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_session_still_open_in_an_older_build_is_left_alone() {
        let base = folder_with("adopt-open", &[]);
        let old = base.join("rTorrent Lite/session.db");
        let store = underpass_store::Store::open(&old).unwrap();
        assert!(super::adopt_old_data_dir(&base).is_err());
        assert!(old.exists());
        assert!(!base.join("Underpass").exists());
        drop(store);
        super::adopt_old_data_dir(&base).unwrap();
        assert!(base.join("Underpass/session.db").exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_first_run_has_nothing_to_move() {
        let base = folder_with("adopt-none", &[]);
        super::adopt_old_data_dir(&base).unwrap();
        assert!(!base.exists());
    }

    #[test]
    fn a_move_takes_every_file_and_tidies_the_old_folders() {
        let files = ["show/a.mkv", "show/extras/b.srt"];
        let old = folder_with("ok-old", &files);
        let new = folder_with("ok-new", &[]);
        let job = super::storage::MoveJob {
            files: files.iter().map(|s| s.to_string()).collect(),
            file_dirs: vec!["show".into(), "show/extras".into()],
            old_root: old.clone(),
            new_root: new.clone(),
            piece_store: Arc::new(PieceStore::new(old.clone(), Geometry::new(1, 1, vec![
                FileSpec { relative: files[0].into(), offset: 0, length: 1 }
            ])).unwrap()),
            present: vec![],
            hashes: underpass_hash::PieceHashes::default(),
        };
        super::storage::run_move(&job).unwrap();
        for f in files {
            assert_eq!(std::fs::read(new.join(f)).unwrap(), f.as_bytes());
            assert!(!old.join(f).exists());
        }
        assert!(
            !old.join("show").exists(),
            "the emptied folders are removed"
        );
        let _ = std::fs::remove_dir_all(&old);
        let _ = std::fs::remove_dir_all(&new);
    }

    #[test]
    fn a_move_that_fails_part_way_puts_everything_back() {
        let files = ["a.bin", "sub/b.bin"];
        let old = folder_with("undo-old", &files);
        let new = folder_with("undo-new", &[]);
        // A file where the second one's folder must go makes it fail.
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("sub"), b"in the way").unwrap();
        let list: Vec<String> = files.iter().map(|s| s.to_string()).collect();
        let err = super::storage::relocate_files(&list, &old, &new).unwrap_err();
        assert!(err.contains("cannot create"), "{err}");
        for f in files {
            assert_eq!(
                std::fs::read(old.join(f)).unwrap(),
                f.as_bytes(),
                "{f} is back"
            );
        }
        assert!(!new.join("a.bin").exists());
        let _ = std::fs::remove_dir_all(&old);
        let _ = std::fs::remove_dir_all(&new);
    }

    #[test]
    fn torrents_and_magnets_on_the_command_line_are_opened() {
        let args: Vec<String> = [
            "underpass.exe",
            "--log",
            r"C:\dl\Big Buck Bunny.TORRENT",
            "--rpc-port",
            "9000",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "notes.txt",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            super::items_to_open(&args),
            vec![
                r"C:\dl\Big Buck Bunny.TORRENT".to_string(),
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string(),
            ]
        );
        // The program name and flags alone open nothing.
        assert!(super::items_to_open(&["x.exe".to_string(), "--log".to_string()]).is_empty());
    }

    use super::*;
    use super::run_loop::{pending_name_for_path, placeholder_row, service_torrents};
    use super::storage::{
        add_parsed_with_start, change_file_priorities, chosen_or_downloads, resolve_download_dir,
    };
    use underpass_core::{FilePriority, TorrentPriority, TorrentState};
    use underpass_disk::{FileSpec, Geometry, PieceStore};
    use underpass_model::UiState;

    #[test]
    fn batch_file_priority_reenables_a_shared_piece_and_preserves_siblings() {
        let mut raw = b"d4:infod5:filesld6:lengthi1e4:pathl1:aeed6:lengthi1e4:pathl1:beed6:lengthi1e4:pathl1:ceee4:name4:show12:piece lengthi16384e6:pieces20:".to_vec();
        raw.extend_from_slice(&underpass_hash::hash_piece_v1(b"abc"));
        raw.extend_from_slice(b"ee");
        let torrent = underpass_core::parse_torrent(&raw).unwrap();
        let store = Store::open_in_memory().unwrap();
        let dir = folder_with("folder-priority", &[]);
        let mut engines = Vec::new();
        let id = add_parsed_with_start(
            &torrent, dir.to_str().unwrap(), &mut engines, &store, &underpass_engine::Config::shared(), true,
            vec![FilePriority::DoNotDownload, FilePriority::DoNotDownload, FilePriority::Normal],
            TorrentPriority::High,
        ).unwrap();
        let h = &mut engines[0];
        h.session.engine.seed_have(&[true]);
        store.set_piece_presence(id, &[true]).unwrap();

        change_file_priorities(h, &store, &[1, 0], FilePriority::Low).unwrap();
        assert_eq!(h.session.engine.stored(), [false]);
        assert!(!h.session.engine.has_piece(0));
        assert_eq!(h.priority, TorrentPriority::High);
        assert_eq!(store.piece_presence(id).unwrap(), [false]);
        assert_eq!(store.file_priorities(id, 3).unwrap(), [FilePriority::Low, FilePriority::Low, FilePriority::Normal]);
        drop(engines);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn torrent_tiers_take_precedence_over_file_tiers_in_each_scheduling_pass() {
        let store = Store::open_in_memory().unwrap();
        let root = folder_with("torrent-priority", &[]);
        let mut engines = Vec::new();
        let file_priorities = [FilePriority::Low, FilePriority::High];

        for (name, priority, available_piece) in [
            (b'l', TorrentPriority::Low, 1),
            (b'n', TorrentPriority::Normal, 0),
            (b'h', TorrentPriority::High, 0),
        ] {
            let mut raw = b"d4:infod5:filesld6:lengthi16384e4:pathl1:aeed6:lengthi16384e4:pathl1:beee4:name1:".to_vec();
            raw.push(name);
            raw.extend_from_slice(b"12:piece lengthi16384e6:pieces40:");
            raw.extend_from_slice(&[0x37; 40]);
            raw.extend_from_slice(b"ee");
            let torrent = underpass_core::parse_torrent(&raw).unwrap();
            let dir = root.join(char::from(name).to_string());
            add_parsed_with_start(
                &torrent, dir.to_str().unwrap(), &mut engines, &store, &underpass_engine::Config::shared(), true,
                file_priorities.to_vec(), priority,
            ).unwrap();
            let h = engines.last_mut().unwrap();

            // Attach a ready peer to the scheduler with only one file's piece.
            let engine = &mut h.session.engine;
            let mut peer = engine.new_connection();
            peer.accept_handshake(&underpass_wire::build_handshake(torrent.info_hash, [0; 8], [0x42; 20])).unwrap();
            let (id, _) = engine.add_connection(peer);
            engine.on_peer_message(id, underpass_wire::Message::Bitfield {
                bits: underpass_wire::bitfield(2, |piece| piece == available_piece),
            });
            engine.on_peer_message(id, underpass_wire::Message::unchoke());
        }

        // One new block fits per pass. Once higher tiers have their only
        // eligible piece in flight the next tier can use the allowance.
        for expected in [[0, 0, 1], [0, 1, 1], [1, 1, 1]] {
            let limits = underpass_engine::SharedLimits::new(Some(u64::from(underpass_engine::BLOCK_SIZE)), None);
            for h in &mut engines {
                h.session.set_global_limits(limits.clone());
            }
            service_torrents(&mut engines, &store);
            let in_flight: Vec<_> = engines.iter()
                .map(|h| h.session.engine.in_flight_count())
                .collect();
            assert_eq!(in_flight, expected);
        }
        assert_eq!(engines[2].store.priorities().as_ref(), &file_priorities);
        for h in engines {
            let _ = std::fs::remove_dir(&h.download_dir);
        }
        let _ = std::fs::remove_dir(&root);
    }

    #[test]
    fn reselecting_a_skipped_file_reopens_the_download_and_persists_its_priority() {
        let mut raw = b"d4:infod6:lengthi1e4:name8:file.bin12:piece lengthi16384e6:pieces20:".to_vec();
        raw.extend_from_slice(&underpass_hash::hash_piece_v1(b"a"));
        raw.extend_from_slice(b"ee");
        let torrent = underpass_core::parse_torrent(&raw).unwrap();
        let store = Store::open_in_memory().unwrap();
        let dir = folder_with("file-priority", &[]);
        let mut engines = Vec::new();
        let id = add_parsed_with_start(
            &torrent,
            dir.to_str().unwrap(),
            &mut engines,
            &store,
            &underpass_engine::Config::shared(),
            true,
            vec![FilePriority::DoNotDownload],
            TorrentPriority::Normal,
        ).unwrap();
        let h = &mut engines[0];
        assert_eq!(h.state(), TorrentState::Done);
        assert!(h.done);
        change_file_priorities(h, &store, &[0], FilePriority::High).unwrap();
        assert_eq!(h.state(), TorrentState::Downloading);
        assert!(!h.done);
        let stored = store.list_torrents().unwrap().pop().unwrap();
        let restored = TorrentHandle::restore(&store, &stored, &dir, &underpass_engine::Config::shared()).unwrap();
        assert_eq!(restored.id, id);
        assert_eq!(restored.to_row((0, 0)).file_priority(0), FilePriority::High);
        assert_eq!(restored.state(), TorrentState::Downloading);
        drop(engines);
        drop(restored);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn a_torrent_path_names_its_placeholder() {
        assert_eq!(pending_name_for_path(r"C:\x\bbb.torrent"), "bbb");
        assert_eq!(
            pending_name_for_path(r"C:\x\ubuntu-26.04.iso.torrent"),
            "ubuntu-26.04.iso"
        );
        // A path with no extension keeps its file name.
        assert_eq!(pending_name_for_path(r"C:\x\no-extension"), "no-extension");
    }

    #[test]
    fn the_chosen_folder_wins() {
        assert_eq!(
            resolve_download_dir(Some(r"D:\media")),
            PathBuf::from(r"D:\media"),
            "the folder chosen in the add flow wins (FR-5)"
        );
    }

    #[test]
    fn an_add_without_a_folder_uses_the_default_one() {
        let (tx, _rx) = underpass_model::snapshot::snapshot_slot();
        let store = Store::open_in_memory().unwrap();
        let mut publisher = run_loop::Publisher::new(&tx, underpass_engine::Config::shared());
        assert_eq!(publisher.download_dir_for(&None), None, "no default: ask");

        publisher.set_default_download_dir(&store, Some(r" D:\media "));
        assert_eq!(
            store.setting_str(SETTING_DEFAULT_DOWNLOAD_DIR).unwrap().as_deref(),
            Some(r"D:\media"),
            "the default survives a restart"
        );
        assert_eq!(publisher.download_dir_for(&None).as_deref(), Some(r"D:\media"));
        // A folder the add named still wins.
        assert_eq!(
            publisher.download_dir_for(&Some(r"E:\x".into())).as_deref(),
            Some(r"E:\x")
        );

        publisher.set_default_download_dir(&store, None);
        assert_eq!(publisher.download_dir_for(&None), None, "cleared: ask again");
    }

    #[test]
    fn without_a_choice_the_data_goes_to_downloads() {
        let downloads = PathBuf::from(underpass_disk::default_download_dir());
        assert_eq!(resolve_download_dir(None), downloads);
        // A blank answer from the prompt means the same as no answer.
        assert_eq!(resolve_download_dir(Some("   ")), downloads);
        assert_eq!(chosen_or_downloads(Some(" D:\\media ")), r"D:\media");
    }

    #[test]
    fn headless_limits_are_in_kib_per_second() {
        assert_eq!(
            parse_headless_command("limit 1024 0"),
            Some(Command::SetGlobalLimits {
                download: Some(1024 * 1024),
                upload: None,
            })
        );
        assert_eq!(
            parse_headless_command("limit 3 0 50"),
            Some(Command::SetSpeedLimits {
                id: 3,
                download: None,
                upload: Some(50 * 1024),
            })
        );
        assert_eq!(parse_headless_command("limit fast"), None);
    }

    #[test]
    fn a_headless_add_can_name_the_folder() {
        assert_eq!(
            parse_headless_command(r"add C:\x\b.torrent D:\media"),
            Some(Command::AddTorrent {
                path: r"C:\x\b.torrent".into(),
                download_dir: Some(r"D:\media".into()),
            })
        );
        assert_eq!(
            parse_headless_command(r"add C:\x\b.torrent"),
            Some(Command::AddTorrent {
                path: r"C:\x\b.torrent".into(),
                download_dir: None,
            })
        );
        assert_eq!(
            parse_headless_command("magnet magnet:?xt=urn:btih:00"),
            Some(Command::AddMagnet {
                uri: "magnet:?xt=urn:btih:00".into(),
                download_dir: None,
            })
        );
    }

    #[test]
    fn a_placeholder_row_reads_as_queued_and_empty() {
        let row = placeholder_row(-3, "ubuntu.iso");
        assert_eq!(row.id, -3);
        assert_eq!(row.name, "ubuntu.iso");
        assert_eq!(row.state, UiState::Queued);
        assert_eq!(row.state.as_str(), "queued");
        assert_eq!(row.reason.as_deref(), Some("adding"));
        assert_eq!(row.fraction, 0.0);
        assert_eq!(row.download_rate, 0);
        assert_eq!(row.connected_peers, 0);
        assert!(row.files.is_empty());
    }
}
