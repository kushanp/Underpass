use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use underpass_core::{SeedDefaults, TorrentPriority};
use underpass_log::Level;
use underpass_model::{Command, Notice, RateTracker, StatusBar, TorrentRow, UiState, ViewModel};
use underpass_store::Store;
use super::{AnnounceDone, FAILURES, SETTING_BLOCK_POOL, SETTING_DEFAULT_DOWNLOAD_DIR, SETTING_LAST_DOWNLOAD_DIR, announce_due, collect_announces, log_peer, log_torrent, process_private_bytes, release_idle_torrent, report_failure, send_stop_in_background, shut_down, stop_announce, thread_count};
use super::commands::{Discovery, handle_command};
use super::inbox::{Event, Waker};
use super::picking::Picking;
use super::plugins::PluginHost;
use super::rpc::{RpcCall, answer_rpc};
use super::settings::{SavedOptions, saved_default_download_dir, settings_snapshot};
use super::storage::add_torrent_bytes;
use super::torrent::{Run, Stage, TorrentHandle, apply_seeding_limits, collect_checks, note_disk_failure, resolve_magnet_metadata};

/// The engine thread's state: every torrent, the database, discovery, the
/// plugins and the view model (PLAN-architecture.md A2). It was the run
/// loop's seven arguments and a dozen locals.
pub(super) struct Engine {
    pub(super) engines: Vec<TorrentHandle>,
    pub(super) store: Store,
    pub(super) publisher: Publisher,
    pub(super) discovery: Discovery,
    pub(super) plugins: PluginHost,
    /// One listening socket serves every torrent: an inbound peer names the
    /// torrent it wants in its handshake, and the socket routes it (FR-23).
    listener: Option<underpass_engine::SessionListener>,
    listen_failure_reported: bool,
    /// Magnet ids count down from -1. Deriving them from the engine count
    /// instead would hand the same id to two magnets as soon as a torrent was
    /// removed, and a duplicate id makes a row ambiguous to select or command.
    next_magnet_id: i64,
    /// Finished tracker announces come back from the network pool here.
    announce_tx: mpsc::Sender<AnnounceDone>,
    announce_rx: mpsc::Receiver<AnnounceDone>,
    laps: TickLaps,
    last_persist: Instant,
    last_status: Instant,
    network_revision: u64,
    /// When the last timed pass ran, for the rate samples.
    last_pass: Instant,
    /// Seconds carried into the announcer. Truncating each pass to whole
    /// seconds is always 0, and a failed announce was never retried.
    announce_frac: f64,
    /// When the sessions were last serviced outside the timed pass.
    last_service: Instant,
    inbox: mpsc::Receiver<Event>,
    waker: Waker,
}

/// The timed pass: choking, rate samples, announces, discovery, the
/// snapshot. The window repaints at 4 Hz, and this matches it (FR-43).
const PASS_EVERY: Duration = Duration::from_millis(250);

/// The least time between two event-driven services of the sessions. A
/// burst of wakes (dials, disk answers) is served together rather than one
/// full sweep of every session per wake.
const SERVICE_GAP: Duration = Duration::from_millis(5);

impl Engine {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        engines: Vec<TorrentHandle>,
        store: Store,
        model_tx: Option<&underpass_model::snapshot::SnapshotWriter>,
        discovery: Discovery,
        plugins: PluginHost,
        inbox: mpsc::Receiver<Event>,
        waker: Waker,
        config: Arc<underpass_engine::Config>,
    ) -> Self {
        let mut publisher = Publisher::new(model_tx, config);
        plugins.refresh_panel(&store, &mut publisher);
        publisher.last_download_dir = store
            .setting_str(SETTING_LAST_DOWNLOAD_DIR)
            .ok()
            .flatten()
            .filter(|d| !d.trim().is_empty());
        publisher.default_download_dir = saved_default_download_dir(&store);
        let options = SavedOptions::load(&store);
        // For the engine's own messages, with or without a window.
        underpass_model::units::set_current(options.units);
        publisher.options = Some(options);
        publisher.updates.load(&store);
        publisher.picking = Picking::load(&store, &plugins.registry, &publisher.config);
        // Restored magnets already hold ids counting down from -1.
        let next_magnet_id = engines.iter().map(|h| h.id).min().unwrap_or(0).min(0);
        let (announce_tx, announce_rx) = mpsc::channel::<AnnounceDone>();
        let now = Instant::now();
        Self {
            engines,
            store,
            publisher,
            discovery,
            plugins,
            listener: None,
            listen_failure_reported: false,
            next_magnet_id,
            announce_tx,
            announce_rx,
            laps: TickLaps::default(),
            last_persist: now,
            last_status: now,
            network_revision: underpass_net::stack().revision(),
            last_pass: now,
            announce_frac: 0.0,
            last_service: now,
            inbox,
            waker,
        }
    }

    /// Run until the app exits: wait on the inbox, act on each event at
    /// once, and do the timed work when it is due.
    pub(super) fn run(mut self) {
        self.plugins.observe(&self.engines, &self.store, &self.publisher);
        let mut next_pass = Instant::now();
        let mut service_due: Option<Instant> = None;
        loop {
            let now = Instant::now();
            if now >= next_pass {
                // Plugins may queue commands from their timed hooks.
                if !self.timed_pass() || !self.drain_side_channels() {
                    return self.exit();
                }
                next_pass = Instant::now() + PASS_EVERY;
                service_due = None;
                continue;
            }
            if service_due.is_some_and(|due| now >= due) {
                service_due = None;
                self.service();
            }
            let until = service_due.map_or(next_pass, |due| due.min(next_pass));
            let first = match self.inbox.recv_timeout(until.saturating_duration_since(now)) {
                Ok(event) => event,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                // The engine holds a sender itself, so this does not happen.
                Err(mpsc::RecvTimeoutError::Disconnected) => return self.exit(),
            };
            let mut events = vec![first];
            while let Ok(event) = self.inbox.try_recv() {
                events.push(event);
            }
            let mut woken = false;
            let mut acted = false;
            for event in events {
                match event {
                    Event::Command(cmd) => {
                        if !self.command(&cmd) {
                            return self.exit();
                        }
                        acted = true;
                    }
                    Event::Rpc(call) => {
                        self.rpc(call);
                        acted = true;
                    }
                    Event::Wake => {
                        self.waker.taken();
                        woken = true;
                    }
                }
            }
            if !self.drain_side_channels() {
                return self.exit();
            }
            if woken {
                // Serve the sessions now, unless they were served a moment
                // ago: then shortly, so a burst is served once.
                let due = self.last_service + SERVICE_GAP;
                if Instant::now() >= due {
                    self.service();
                } else {
                    service_due = Some(service_due.map_or(due, |d| d.min(due)));
                }
            }
            if acted && !self.publisher.publish(&self.engines) {
                return self.exit();
            }
        }
    }

    /// Act on one command. False when the app is exiting.
    fn command(&mut self, cmd: &Command) -> bool {
        let keep_going = handle_command(
            cmd,
            &mut self.engines,
            &self.store,
            &mut self.publisher,
            &mut self.discovery,
            &mut self.plugins,
            &mut self.next_magnet_id,
        );
        if keep_going {
            self.plugins.observe(&self.engines, &self.store, &self.publisher);
        }
        keep_going
    }

    /// Answer one RPC request through the same handler (FR-57).
    fn rpc(&mut self, call: RpcCall) {
        let response = answer_rpc(
            call.action,
            &mut self.engines,
            &self.store,
            &mut self.publisher,
            &mut self.discovery,
            &mut self.plugins,
            &mut self.next_magnet_id,
        );
        self.plugins.observe(&self.engines, &self.store, &self.publisher);
        let _ = call.reply.send(response);
    }

    /// Commands a plugin queued, and `.torrent` files fetched from a URL.
    /// False when the app is exiting.
    fn drain_side_channels(&mut self) -> bool {
        for cmd in self.plugins.pending() {
            if !self.command(&cmd) {
                return false;
            }
        }
        self.publisher.updates.collect(&self.store);
        while let Ok(fetch) = self.publisher.fetch_rx.try_recv() {
            match fetch.result {
                Ok(raw) => {
                    let policy = self.plugins.directory_policy().filter(|_| fetch.routed);
                    add_torrent_bytes(
                        &raw,
                        "Downloaded file",
                        &fetch.dir,
                        policy.as_deref(),
                        &mut self.engines,
                        &self.store,
                        &self.publisher.config,
                    );
                }
                Err(e) => report_failure(format!("Could not fetch the torrent file: {e}")),
            }
            self.publisher.end_pending(&self.engines, fetch.id);
            self.plugins.observe(&self.engines, &self.store, &self.publisher);
        }
        true
    }

    /// Serve the sessions between timed passes, because something they wait
    /// for finished: a dial, an inbound handshake, a disk answer, a check.
    fn service(&mut self) {
        self.last_service = Instant::now();
        if self.publisher.waiting_for_vpn {
            collect_checks(&mut self.engines, &self.store);
            return;
        }
        self.pump_listener();
        service_torrents(&mut self.engines, &self.store);
        collect_checks(&mut self.engines, &self.store);
        collect_announces(&mut self.engines, &self.announce_rx);
        self.plugins.observe(&self.engines, &self.store, &self.publisher);
    }

    /// The app is exiting: tell the trackers, flush, and stop.
    fn exit(mut self) {
        if let Some(tx) = &self.publisher.model_tx {
            let _ = tx.publish(ViewModel::default());
        }
        self.laps.report_longest();
        let (tcp, utp) = underpass_engine::udp::opened();
        underpass_log::info!("peer connections opened: {tcp} over TCP, {utp} over µTP");
        self.plugins.shutdown(&self.engines, &self.store, &self.publisher);
        shut_down(&mut self.engines, &self.store);
    }

    /// Bind the shared listening socket on the first torrent, then hand
    /// whatever it accepted to the session that owns the info hash the peer
    /// named. A bind that fails is reported once and retried quietly: the
    /// port may be held by another instance that then exits.
    fn pump_listener(&mut self) {
        if self.listener.is_none()
            && !self.engines.is_empty()
            && (!underpass_net::stack().embedded() || underpass_net::stack().forwarded_port().is_some())
        {
            let port = self.publisher.config.listen_port();
            match underpass_engine::SessionListener::bind(port) {
                Ok(mut bound) => {
                    // Before µTP is accepted: its inbound peers read the
                    // encryption mode from here too.
                    bound.share(self.publisher.config.clone());
                    underpass_log::info!("listening for peers on port {}", bound.port());
                    if bound.accept_utp() {
                        underpass_log::info!("accepting µTP peers on UDP port {}", bound.port());
                    }
                    self.listener = Some(bound);
                }
                Err(e) => {
                    if !self.listen_failure_reported {
                        underpass_log::warn!("cannot listen for peers on port {port}: {e}");
                        self.listen_failure_reported = true;
                    }
                }
            }
        }
        if let Some(bound) = &self.listener {
            // Only a running torrent takes inbound peers: a paused one is not
            // ticked, so a peer handed to it was held open and never served
            // (NFR-5). A peer for a paused torrent is refused.
            let mut sessions: Vec<&mut underpass_engine::Session> = self
                .engines
                .iter_mut()
                .filter(|h| !h.paused())
                .map(|h| &mut h.session)
                .collect();
            let routed = bound.pump(&mut sessions);
            if routed > 0 {
                underpass_log::debug!("accepted {routed} inbound peer(s)");
            }
        }
    }

    /// The timed pass. False when the app is exiting.
    fn timed_pass(&mut self) -> bool {
        let Engine {
            engines,
            store,
            publisher,
            discovery,
            plugins,
            laps,
            ..
        } = self;
        let store = &*store;
        retire_previews(engines, discovery);
        plugins.tick(engines, store, publisher);
        let revision = underpass_net::stack().revision();
        publisher.waiting_for_vpn = !underpass_net::stack().ready();
        if revision != self.network_revision {
            underpass_log::info!(
                "VPN transport {}",
                if publisher.waiting_for_vpn {
                    "waiting"
                } else {
                    "ready"
                }
            );
            self.network_revision = revision;
            self.listener = None;
            for h in engines.iter_mut() {
                h.session.reset_network();
                h.announcer = None;
                h.tracker_batch.clear();
                h.announced_once = false;
                h.session.policies_installed = false;
            }
            *discovery = Discovery::new(&plugins.registry, discovery.pex, &publisher.config);
        }
        if !publisher.waiting_for_vpn && publisher.model_tx.is_some() {
            publisher.updates.tick();
        }
        if publisher.waiting_for_vpn {
            collect_checks(engines, store);
            for h in engines.iter_mut() {
                record_durable(h, store);
            }
            plugins.observe(engines, store, publisher);
            plugins.cells(engines, publisher);
            self.last_pass = Instant::now();
            return publisher.publish(engines);
        }
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_pass).as_secs_f64();
        self.last_pass = now;
        laps.start();

        // Resolve any magnet still waiting for its `.torrent` (FR-21). A magnet
        // has no file list, so nothing can be downloaded until the metadata
        // arrives; this is what unblocks it.
        resolve_magnet_metadata(engines, store, plugins.directory_policy().as_deref());
        retire_previews(engines, discovery);

        plugins.install(engines, discovery.pex);
        publisher.picking.install(engines);
        laps.lap("magnets");
        self.pump_listener();
        let Engine {
            engines,
            store,
            publisher,
            discovery,
            plugins,
            laps,
            ..
        } = self;
        let store = &*store;
        laps.lap("listener");
        service_torrents(engines, store);
        self.last_service = Instant::now();
        laps.lap("service");

        plugins.observe(engines, store, publisher);
        collect_checks(engines, store);
        plugins.observe(engines, store, publisher);

        // Nothing downloading means no piece is about to need a buffer, so
        // the spares go back to the system (NFR-5).
        if !engines.iter().any(|h| !h.paused() && !h.done) {
            underpass_disk::release_spare_buffers();
        }

        // A piece is assembled whole in the block pool, so a piece larger
        // than the pool can never be held and the torrent would sit at 0%
        // forever. Say so instead (NFR-6).
        let block_pool = underpass_budget::current().limit(underpass_budget::Pool::Blocks);
        for h in engines
            .iter_mut()
            .filter(|h| !h.paused() && !h.done && h.piece_count > 0)
        {
            let piece = u64::from(h.store.geometry().piece_length);
            if piece > block_pool {
                h.run = Run::Failed;
                h.reason = Some(format!(
                    "pieces of {} MiB do not fit the {} MiB block pool; raise {SETTING_BLOCK_POOL}",
                    piece.div_ceil(1 << 20),
                    block_pool >> 20
                ));
                release_idle_torrent(h);
                let _ = store.set_state(h.id, h.state(), h.reason.as_deref());
                underpass_log::error!(
                    "torrent {}: {}",
                    h.id,
                    h.reason.as_deref().unwrap_or_default()
                );
            }
        }

        // A periodic line per running torrent, so a stall can be read from
        // the log: which of peers, requests, or buffers ran out.
        if self.last_status.elapsed() >= STATUS_EVERY {
            self.last_status = Instant::now();
            for h in engines.iter().filter(|h| !h.paused()) {
                let e = &h.session.engine;
                let c = e.counters();
                log_torrent(
                    Level::Info,
                    &h.name,
                    format_args!(
                        "status: {}/{} pieces, {} peers ({} unchoked), {} requests out, {} open / {} buffered pieces, {} budget refusals, {} hash failures, {} banned, {} request timeouts",
                        e.progress().completed_pieces,
                        e.piece_count(),
                        e.progress().connected_peers,
                        e.unchoked_count(),
                        e.in_flight_count(),
                        e.open_pieces(),
                        e.assembling_count(),
                        c.budget_refusals,
                        c.pieces_rejected,
                        c.peers_banned,
                        c.requests_timed_out,
                    ),
                );
            }
        }

        // Write the counters and states every so often, so a crash loses at
        // most this much of them. Piece progress is written as it happens.
        laps.lap("peers");
        if self.last_persist.elapsed() >= PERSIST_EVERY {
            persist_state(engines, store);
            self.last_persist = Instant::now();
        }
        laps.lap("persist");
        discovery.poll(engines);
        laps.lap("discovery");
        publisher.mapping_label = match &mut discovery.mapper {
            None if underpass_net::stack().embedded() => {
                if let Some(port) = underpass_net::stack().forwarded_port() {
                    for h in engines.iter_mut() {
                        if let Some(a) = &mut h.announcer {
                            a.set_port(port);
                        }
                    }
                    format!("tunnel port {port}")
                } else {
                    "outbound only".into()
                }
            }
            None => "disabled".into(),
            Some(mapper) => {
                mapper.poll();
                if let Some(port) = mapper.port() {
                    for h in engines.iter_mut() {
                        if let Some(a) = &mut h.announcer {
                            a.set_port(port);
                        }
                    }
                    mapper
                        .external_ip()
                        .map_or_else(|| format!("port {port}"), |ip| format!("{port} -> {ip}"))
                } else {
                    "unmapped".into()
                }
            }
        };
        laps.lap("nat");
        // Sample the rates before applying limits, so the displayed rate is the
        // one the UI will show.
        publisher.sample(engines, elapsed);

        // Apply the seeding limits (FR-10, FR-11).
        let defaults = publisher.options.map_or_else(SeedDefaults::default, |o| o.seeding);
        for h in engines.iter_mut() {
            apply_seeding_limits(h, &defaults, elapsed);
        }

        plugins.observe(engines, store, publisher);
        plugins.cells(engines, publisher);
        if !publisher.publish(engines) {
            // The window is gone: the app is exiting.
            return false;
        }

        laps.lap("publish");
        // Announce to the trackers (FR-20). The announces themselves run on
        // the network pool; this only starts the due ones and collects the
        // ones that finished.
        collect_announces(engines, &self.announce_rx);
        self.announce_frac += elapsed;
        let announce_secs = self.announce_frac as u64;
        self.announce_frac -= announce_secs as f64;
        announce_due(engines, announce_secs, &self.announce_tx);

        laps.lap("announce");
        laps.finish();
        true
    }
}

/// Files stated on one tick. A large torrent is covered over successive
/// ticks so a pass stays short (NFR-13).
const FILE_PROBE_BATCH: usize = 64;

/// Let higher-priority sessions claim shared bandwidth first. Each session
/// selects pieces using its own file priorities, and sends only what its
/// peers and rate limits allow.
pub(super) fn service_torrents(engines: &mut [TorrentHandle], store: &Store) {
    let now = Instant::now();
    for priority in TorrentPriority::ALL {
        for h in engines.iter_mut().filter(|h| h.priority == priority) {
            // A check hashes on its own thread and zero-fills a missing file
            // into a bad piece. Probing here would race that and turn the
            // verify into a hard error. Magnets have nothing on disk yet.
            if matches!(h.stage, Stage::Ready) && h.run != Run::Failed {
                if let Err(reason) = h.session.engine.probe_stored_data(FILE_PROBE_BATCH) {
                    note_disk_failure(h, store, reason);
                }
            }
            if h.paused() {
                h.session.discard_finished_dials();
                // A paused torrent's last pieces may still come back from
                // the disk worker.
                record_durable(h, store);
                continue;
            }
            let report = h.session.tick_at(Duration::ZERO, now);
            for (addr, why) in &report.dial_failures {
                // A peer address is redacted at INFO and above (NFR-35).
                log_peer(Level::Info, addr, format_args!("did not connect: {why}"));
            }
            for addr in &report.new_peers {
                log_peer(Level::Info, addr, format_args!("connected"));
            }
            for (addr, why) in &report.dropped {
                underpass_log::debug!("peer {addr} dropped: {why}");
            }
            for (ip, reason) in &report.banned {
                log_torrent(Level::Warn, &h.name, format_args!("banned a peer: {}", reason.as_str()));
                log_peer(Level::Warn, &ip.to_string(), format_args!("banned: {}", reason.as_str()));
            }
            record_progress(h, &report, store);
            if let Some(reason) = report.disk_fault {
                note_disk_failure(h, store, reason);
            }
            // A hybrid piece matched its v1 hash but not its v2 tree: the two
            // halves describe different data, and the torrent is refused
            // (FR-3). It stops as a disk fault does, with the reason shown.
            if h.session.engine.is_unreconcilable() && h.run != Run::Failed {
                note_disk_failure(h, store, UNRECONCILABLE.to_string());
            }
        }
    }
}

fn retire_previews(engines: &mut Vec<TorrentHandle>, discovery: &mut Discovery) {
    engines.retain_mut(|h| {
        if h.preview().as_ref().is_some_and(|preview| !preview.pending()) {
            if let Some(stop) = stop_announce(h) {
                send_stop_in_background(h.name.clone(), stop);
            }
            discovery.stopped(h);
            false
        } else {
            true
        }
    });
}

/// Why a hybrid whose halves disagree is stopped (FR-3).
pub(super) const UNRECONCILABLE: &str =
    "this hybrid torrent's v1 piece hashes do not match its v2 Merkle tree, so it was stopped";

/// Times each phase of the engine loop, and logs the breakdown when one pass
/// runs long (Â§5.4).
///
/// Everything on the engine thread must stay short: a slow pass delays every
/// peer, every torrent, and the window's rows. This is what names the phase
/// responsible instead of leaving a stall to guesswork.
#[derive(Default)]
pub(super) struct TickLaps {
    pub(super) started: Option<Instant>,
    pub(super) mark: Option<Instant>,
    pub(super) laps: Vec<(&'static str, Duration)>,
    pub(super) last_report: Option<Instant>,
    /// The longest pass so far and its phases, logged at exit.
    pub(super) longest: Option<(Duration, String)>,
    /// Passes run, for the exit summary.
    pub(super) passes: u64,
}

impl TickLaps {
    /// A pass longer than this is reported: the engine thread's budget
    /// (PLAN-architecture.md A4). One over a second is a warning.
    const SLOW: Duration = Duration::from_millis(50);
    const VERY_SLOW: Duration = Duration::from_secs(1);
    /// At most one report per this long, so a slow loop does not flood the log.
    const REPORT_EVERY: Duration = Duration::from_secs(10);

    pub(super) fn start(&mut self) {
        let now = Instant::now();
        self.started = Some(now);
        self.mark = Some(now);
        self.laps.clear();
    }

    /// Close the phase that ran since the last mark.
    pub(super) fn lap(&mut self, phase: &'static str) {
        let now = Instant::now();
        if let Some(mark) = self.mark {
            self.laps.push((phase, now.saturating_duration_since(mark)));
        }
        self.mark = Some(now);
    }

    pub(super) fn finish(&mut self) {
        let Some(started) = self.started else {
            return;
        };
        let total = started.elapsed();
        self.passes += 1;
        if self.longest.as_ref().is_none_or(|(d, _)| total > *d) {
            self.longest = Some((total, self.summary()));
        }
        let quiet = self
            .last_report
            .is_some_and(|t| t.elapsed() < Self::REPORT_EVERY);
        if total < Self::SLOW || quiet {
            return;
        }
        self.last_report = Some(Instant::now());
        if total >= Self::VERY_SLOW {
            underpass_log::warn!("engine pass took {}ms ({})", total.as_millis(), self.summary());
        } else {
            underpass_log::info!("engine pass took {}ms ({})", total.as_millis(), self.summary());
        }
    }

    /// The phases of the pass just run, those over 0.1 ms.
    fn summary(&self) -> String {
        let parts: Vec<String> = self
            .laps
            .iter()
            .filter(|(_, d)| d.as_micros() >= 100)
            .map(|(name, d)| format!("{name} {:.1}ms", d.as_secs_f64() * 1000.0))
            .collect();
        parts.join(", ")
    }

    /// Log the longest pass of the run, the check that the engine thread
    /// stays short (PLAN-architecture.md A4).
    pub(super) fn report_longest(&self) {
        if let Some((took, parts)) = &self.longest {
            underpass_log::info!(
                "longest engine pass of {}: {:.1}ms ({parts})",
                self.passes,
                took.as_secs_f64() * 1000.0
            );
        }
    }
}

pub(super) struct FetchedTorrent {
    pub id: i64,
    pub dir: String,
    /// The add named no folder, so a plugin's folder rule may pick one.
    pub routed: bool,
    pub result: Result<Vec<u8>, underpass_tracker::TrackerError>,
}

/// Publishes the view model the window paints (FR-42, FR-43).
///
/// It is an object rather than a handful of loop locals because a *command*
/// publishes, not only the tick: an add shows its placeholder row before the
/// parsing, the database write, and the first announce happen, so the row is
/// on screen while the work is done rather than after it.
pub(super) struct Publisher {
    pub(super) plugins: underpass_model::view::PluginPanel,
    pub(super) fetch_tx: mpsc::Sender<FetchedTorrent>,
    pub(super) fetch_rx: mpsc::Receiver<FetchedTorrent>,
    /// `None` in a headless run: nothing reads snapshots, so none are built.
    pub(super) model_tx: Option<underpass_model::snapshot::SnapshotWriter>,
    pub(super) rates: RateTracker,
    /// The last per-torrent rates, reused when a command publishes between
    /// ticks rather than sampling again.
    pub(super) sampled: BTreeMap<i64, (u64, u64)>,
    rate_elapsed: f64,
    rate_sampled_at: Option<Instant>,
    pub(super) revision: u64,
    /// Rows for torrents that are still being set up. They have no engine yet,
    /// so they live here instead of in `engines`, and the list shows them last,
    /// which is where the real row will appear.
    pub(super) pending: Vec<TorrentRow>,
    /// The port-mapping state shown in the status bar, refreshed each tick
    /// (FR-23). Stored here because the publisher owns the view model and does
    /// not otherwise see the driver.
    pub(super) mapping_label: String,
    pub(super) waiting_for_vpn: bool,
    /// The folder the last add saved into, which the window's add flow
    /// suggests next. Loaded from and saved to the settings table.
    pub(super) last_download_dir: Option<String>,
    /// The fixed default folder for new torrents, if set under Options.
    /// Loaded from and saved to the settings table.
    pub(super) default_download_dir: Option<String>,
    /// The settings read only at startup, as last saved, for the settings
    /// dialog. `None` until the run loop has loaded them.
    pub(super) options: Option<SavedOptions>,
    /// The most recent failures, numbered in order, for the window to show
    /// once each (FR-50).
    pub(super) notices: Vec<Notice>,
    pub(super) next_notice: u64,
    pub(super) updates: super::updates::Updates,
    /// The piece-picking settings and the orders to choose from.
    pub(super) picking: Picking,
    /// The settings every session and the listener share (encryption, the
    /// fast extension, the listening port, the global limits).
    pub(super) config: Arc<underpass_engine::Config>,
}

impl Publisher {
    pub(super) fn new<'a>(
        model_tx: impl Into<Option<&'a underpass_model::snapshot::SnapshotWriter>>,
        config: Arc<underpass_engine::Config>,
    ) -> Self {
        let model_tx = model_tx.into().cloned();
        let (fetch_tx, fetch_rx) = mpsc::channel();
        Self {
            model_tx,
            fetch_tx,
            fetch_rx,
            plugins: Default::default(),
            rates: RateTracker::default(),
            sampled: BTreeMap::new(),
            rate_elapsed: 0.0,
            rate_sampled_at: None,
            revision: 0,
            pending: Vec::new(),
            mapping_label: "unmapped".to_string(),
            waiting_for_vpn: false,
            last_download_dir: None,
            default_download_dir: None,
            options: None,
            notices: Vec::new(),
            next_notice: 1,
            updates: super::updates::Updates::new(),
            picking: Picking::default(),
            config,
        }
    }

    /// Move reported failures into the snapshot's notice list, keeping the
    /// last few: the window only needs the ones it has not shown yet.
    pub(super) fn collect_failures(&mut self) {
        const KEPT: usize = 16;
        let fresh = match FAILURES.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(_) => return,
        };
        for message in fresh {
            self.notices.push(Notice {
                seq: self.next_notice,
                message,
            });
            self.next_notice += 1;
        }
        let excess = self.notices.len().saturating_sub(KEPT);
        self.notices.drain(..excess);
    }

    /// Remember the folder an add chose, for the next add's suggestion. It is
    /// saved so the suggestion survives a restart.
    pub(super) fn remember_download_dir(&mut self, store: &Store, dir: &str) {
        let dir = dir.trim();
        if dir.is_empty() || self.last_download_dir.as_deref() == Some(dir) {
            return;
        }
        if let Err(e) = store.set_setting_str(SETTING_LAST_DOWNLOAD_DIR, dir) {
            underpass_log::warn!("could not save the last download folder: {e}");
        }
        self.last_download_dir = Some(dir.to_string());
    }

    /// Set or clear the default folder and save it so it survives a restart.
    pub(super) fn set_default_download_dir(&mut self, store: &Store, dir: Option<&str>) {
        let dir = dir.map(str::trim).filter(|d| !d.is_empty());
        if let Err(e) = store.set_setting_str(SETTING_DEFAULT_DOWNLOAD_DIR, dir.unwrap_or("")) {
            underpass_log::warn!("could not save the default download folder: {e}");
        }
        match dir {
            Some(d) => underpass_log::info!("default download folder set to {d}"),
            None => underpass_log::info!("default download folder cleared; adds will ask"),
        }
        self.default_download_dir = dir.map(str::to_string);
    }

    /// The folder an add saves into: the one it chose, else the default.
    pub(super) fn download_dir_for(&self, chosen: &Option<String>) -> Option<String> {
        chosen
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_string)
            .or_else(|| self.default_download_dir.clone())
    }

    /// Record what port mapping is doing, for the status bar (FR-23).
    ///
    /// The label names the outcome rather than a boolean, because the useful
    /// distinction is a working mapping versus a gateway that refused, and a
    /// support bundle should say which (Â§5.4).
    /// Recompute every torrent's rate from the current counters.
    pub(super) fn sample(&mut self, engines: &[TorrentHandle], elapsed: f64) {
        self.rate_elapsed += elapsed;
        // A one-second window keeps the rate legible between incoming bursts.
        if self.rate_elapsed < 1.0 {
            return;
        }
        let totals: Vec<(i64, u64, u64)> = engines
            .iter()
            .map(|h| {
                let c = h.session.engine.counters();
                (h.id, c.received, c.uploaded)
            })
            .collect();
        // A torrent that has gone leaves a stale rate sample behind.
        let live: Vec<i64> = engines
            .iter()
            .map(|h| h.id)
            .chain(self.pending.iter().map(|r| r.id))
            .collect();
        let stale: Vec<i64> = self
            .sampled
            .keys()
            .copied()
            .filter(|id| !live.contains(id))
            .collect();
        for id in stale {
            self.rates.forget(id);
        }
        self.sampled = self.rates.sample(&totals, std::mem::take(&mut self.rate_elapsed));
        self.rate_sampled_at = Some(Instant::now());
    }

    /// Build the snapshot and send it. False means the window is gone.
    pub(super) fn publish(&mut self, engines: &[TorrentHandle]) -> bool {
        self.collect_failures();
        let Some(model_tx) = &self.model_tx else {
            // Headless: no window reads snapshots, so none are built or queued.
            return true;
        };
        let mut rows: Vec<TorrentRow> = engines
            .iter()
            .filter(|h| !h.is_preview())
            .map(|h| {
                let rates = if h.paused() || self.waiting_for_vpn {
                    (0, 0)
                } else {
                    self.sampled.get(&h.id).copied().unwrap_or_default()
                };
                h.to_row(rates)
            })
            .collect();
        if self.waiting_for_vpn {
            for row in &mut rows {
                if !matches!(
                    row.state,
                    UiState::Paused | UiState::Stopped | UiState::Error
                ) {
                    row.reason = Some("Waiting for VPN".into());
                    for tracker in Arc::make_mut(&mut row.trackers) {
                        tracker.status = "Waiting for VPN";
                        tracker.next_announce_in = None;
                    }
                }
            }
        }
        rows.extend(self.pending.iter().cloned());
        let (down, up, peers) = aggregate(&rows);
        self.revision = self.revision.wrapping_add(1);
        let view = ViewModel {
            plugins: self.plugins.clone(),
            torrents: rows,
            status: StatusBar {
                download_rate: down,
                upload_rate: up,
                total_peers: peers,
                listen_port: self.config.listen_port(),
                mapping: self.mapping_label.clone(),
                threads: thread_count(),
                private_bytes: process_private_bytes(),
                budget_refusals: underpass_budget::current().total_refused(),
                vpn: underpass_net::stack().tunnel().map(|t| underpass_model::view::VpnStatus {
                    connected: t.connected,
                    address: t.address.map(|a| a.to_string()),
                    traffic: t.traffic.map(|traffic| underpass_model::view::VpnTraffic {
                        sent: traffic.sent,
                        received: traffic.received,
                    }),
                    kind: match t.kind {
                        underpass_net::TunnelKind::Embedded {
                            config_filename,
                            endpoint,
                            handshake_age,
                        } => underpass_model::view::VpnKind::Embedded {
                            config_filename,
                            endpoint,
                            handshake_age,
                        },
                        underpass_net::TunnelKind::Adapter { name, index } => {
                            underpass_model::view::VpnKind::Adapter { name, index }
                        }
                    },
                }),
            },
            last_download_dir: self.last_download_dir.clone(),
            default_download_dir: self.default_download_dir.clone(),
            encryption: self.config.encryption(),
            settings: self
                .options
                .as_ref()
                .map(|o| settings_snapshot(o, self.default_download_dir.clone(), &self.picking, &self.config)),
            rate_sampled_at: self.rate_sampled_at,
            notices: self.notices.clone(),
            updates: self.updates.panel(),
            revision: self.revision,
            picking_overrides: self.picking.overrides(),
        };
        model_tx.publish(view)
    }

    /// Put a torrent that is still being set up on screen, before the work
    /// that follows it in the command handler.
    pub(super) fn begin_pending(&mut self, engines: &[TorrentHandle], row: TorrentRow) {
        self.pending.push(row);
        self.publish(engines);
    }

    /// Take the placeholder down again: the real row (or the error) replaces
    /// it, and until the handler publishes, the list keeps the old frame.
    pub(super) fn end_pending(&mut self, engines: &[TorrentHandle], id: i64) {
        self.pending.retain(|row| row.id != id);
        self.publish(engines);
    }
}

/// The row shown while a torrent is being set up (FR-13 `queued`).
///
/// It carries the name the user would recognise â€” the `.torrent` file's stem,
/// or a magnet's display name â€” so the list identifies it before the metadata
/// work has produced the real name.
pub(super) fn placeholder_row(id: i64, name: &str) -> TorrentRow {
    TorrentRow {
        id,
        priority: TorrentPriority::Normal,
        name: name.to_string(),
        state: UiState::Queued,
        fraction: 0.0,
        downloaded: 0,
        uploaded: 0,
        download_rate: 0,
        upload_rate: 0,
        connected_peers: 0,
        known_peers: 0,
        banned_peers: 0,
        peers: Arc::from([]),
        trackers: Arc::from([]),
        reason: Some("adding".to_string()),
        total_length: 0,
        piece_count: 0,
        completed_pieces: 0,
        download_dir: String::new(),
        files: Vec::new().into(),
        // A placeholder has no engine yet, so there are no sizes or per-file
        // progress to report either.
        file_sizes: Vec::new().into(),
        file_progress: Vec::new().into(),
        file_priorities: Vec::new().into(),
        seeding: Default::default(),
        download_limit: None,
        upload_limit: None,
        unreconcilable: false,
        // A placeholder has no engine yet, so there is no piece map to draw
        // and the panel shows nothing rather than a grid of missing pieces.
        piece_states: Arc::from(Vec::<bool>::new()),
        active_pieces: Arc::from(Vec::<u32>::new()),
        active_progress: Arc::from(Vec::<(u32, u32)>::new()),
    }
}

/// The name to show for a `.torrent` file that has not been read yet.
pub(super) fn pending_name_for_path(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// Sum the rates and peers across every torrent, for the status bar (FR-41).
pub(super) fn aggregate(rows: &[TorrentRow]) -> (u64, u64, u32) {
    let mut down = 0;
    let mut up = 0;
    let mut peers = 0;
    for r in rows {
        down += r.download_rate;
        up += r.upload_rate;
        peers += r.connected_peers;
    }
    (down, up, peers)
}

/// How often each running torrent's status line is logged.
pub(super) const STATUS_EVERY: Duration = Duration::from_secs(30);

/// How often the counters and states are written while running.
pub(super) const PERSIST_EVERY: Duration = Duration::from_secs(60);

/// Take the pieces the disk worker has made durable into `present`, to be
/// recorded on the next [`record_durable`].
pub(super) fn absorb_durable(h: &mut TorrentHandle) {
    h.session.engine.poll_disk();
    let pieces = h.session.engine.take_durable();
    absorb_pieces(h, &pieces);
}

/// Queue durable pieces for the database. The engine already counts them
/// as stored.
fn absorb_pieces(h: &mut TorrentHandle, pieces: &[u32]) {
    h.unrecorded.extend_from_slice(pieces);
}

/// Record durable pieces as held, all of a torrent's in one transaction
/// (FR-28, FR-31).
///
/// A piece is recorded only once the disk worker has synced its data, so a
/// power cut cannot leave a record of bytes that never reached the disk;
/// and an unclean shutdown re-verifies every recorded piece anyway (NFR-22).
pub(super) fn record_durable(h: &mut TorrentHandle, store: &Store) {
    absorb_durable(h);
    if h.unrecorded.is_empty() {
        return;
    }
    let pieces = std::mem::take(&mut h.unrecorded);
    // A magnet still resolving has no torrent row, and no pieces either.
    let persisted = h.persisted();
    if persisted {
        if let Err(e) = store.mark_pieces_present(h.id, &pieces) {
            underpass_log::warn!("torrent {}: could not record {} piece(s): {e}", h.id, pieces.len());
        }
    }
}

/// Record what a session tick finished: durable pieces go to the database
/// (FR-28, FR-31), and a download that just completed becomes a seed.
pub(super) fn record_progress(
    h: &mut TorrentHandle,
    report: &underpass_engine::SessionReport,
    store: &Store,
) {
    absorb_pieces(h, &report.pieces_durable);
    record_durable(h, store);
    if !report.completed {
        return;
    }
    let persisted = h.persisted();
    // Once: `done` marks the completion as recorded.
    if !h.done && matches!(h.stage, Stage::Ready) {
        h.done = true;
        h.reason = None;
        h.completed_unannounced = h.session.engine.is_full_complete();
        if persisted {
            if h.completed_unannounced {
                let _ = store.mark_complete(h.id);
            } else {
                let _ = store.set_state(h.id, h.state(), None);
            }
        }
        log_torrent(
            Level::Info,
            &h.name,
            format_args!("download complete; {}", h.state().as_str()),
        );
    }
}

/// Write every torrent's state and transfer counters, without the per-piece
/// rows, which [`record_progress`] keeps current (NFR-21).
pub(super) fn persist_state(engines: &[TorrentHandle], store: &Store) {
    for h in engines {
        if !h.persisted() {
            continue;
        }
        let _ = store.set_state(h.id, h.state(), h.reason.as_deref());
        let c = h.session.engine.counters();
        let _ = store.set_counters(h.id, c.downloaded, c.uploaded);
        let _ = store.set_seeded_secs(h.id, h.seeded as u64);
    }
}

/// Write every torrent's state and counters (NFR-28, NFR-29).
///
/// `clean` is false when the disk worker could not finish and sync in time:
/// the session is then left marked unclean, and the next start re-verifies
/// (NFR-22).
pub(super) fn persist_all(engines: &[TorrentHandle], store: &Store, clean: bool) {
    persist_state(engines, store);
    for h in engines {
        if h.persisted() {
            let _ = store.set_piece_presence(h.id, h.session.engine.stored());
        }
    }
    let _ = store.set_clean_shutdown(clean);
    // A check cut short proved nothing, so it runs again on the next start.
    for h in engines.iter().filter(|h| h.checking()) {
        let _ = store.set_torrent_clean(h.id, false);
    }
    let _ = store.checkpoint();
}
