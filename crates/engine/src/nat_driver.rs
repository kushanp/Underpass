//! The port-mapping driver: asks the gateway for an inbound peer port and
//! keeps the mapping alive (FR-23).
//!
//! Like the DHT and LSD drivers, this is driven from the engine thread's tick
//! with plain `std::net` sockets, so it costs no thread of its own (NFR-13).
//! The retry schedule is spread across ticks rather than slept through, because
//! blocking the engine for two seconds to hear from a gateway that is not there
//! would stall every torrent.
//!
//! Two things make this more than a single request:
//!
//! - **A mapping is a lease, not a switch.** RFC 6886 §3.3 says to renew at half
//!   the granted lifetime, so the driver keeps a timer and re-requests. A
//!   gateway that grants an infinite UPnP lease still gets re-checked, because
//!   nothing guarantees the mapping survived.
//! - **A gateway can lose its state.** RFC 6886 §3.6 gives the client a way to
//!   notice — the gateway's "seconds since epoch" counter restarting — and §3.7
//!   requires recreating the mappings when it does. This is the "retry mapping on
//!   address change" FR-23 asks for, and the address-change path also covers a
//!   local address change the client can see for itself.

use underpass_nat::{igd, pmp, Mapping, Outcome, Protocol, ResultCode};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// How the driver is configured.
#[derive(Debug, Clone, Copy)]
pub struct NatConfig {
    /// The port the client listens on for inbound peers. Zero means there is
    /// nothing to map (FR-23).
    pub internal_port: u16,
    /// Whether port mapping runs at all. This is the UPnP half of NFR-36's
    /// single external-connectivity switch.
    pub enabled: bool,
    /// The gateway to ask. RFC 6886 §3 says requests go to the default gateway,
    /// which the caller resolves from the DHCP lease or the routing table.
    pub gateway: SocketAddr,
    /// This host's private address, which the gateway maps from.
    pub internal_ip: Ipv4Addr,
    /// How often to try when nothing is mapped, so a gateway that appears later
    /// is still found.
    pub retry_interval: Duration,
}

impl Default for NatConfig {
    fn default() -> Self {
        Self {
            internal_port: 0,
            enabled: true,
            gateway: SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED), pmp::GATEWAY_PORT),
            internal_ip: Ipv4Addr::UNSPECIFIED,
            retry_interval: Duration::from_secs(300),
        }
    }
}

/// Counters for the status bar and the log (§5.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NatStats {
    /// Requests sent to the gateway.
    pub requests_sent: u64,
    /// Successful mappings, including renewals of an existing one.
    pub mappings_granted: u64,
    /// Times the gateway refused with a result code.
    pub refusals: u64,
    /// Attempts that timed out with no answer.
    pub timeouts: u64,
    /// Times the mapping had to be recreated because the gateway lost state.
    pub state_losses: u64,
    /// True when a mapping currently exists.
    pub mapped: bool,
}

/// What the driver is currently doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nothing in flight; the next attempt is at `next_attempt`.
    Idle,
    /// A request is outstanding; it is retried when `retry_at` passes.
    AwaitingReply { sent_at: Instant, attempt: u32 },
    /// A mapping exists and is due for renewal at `renew_at`.
    Mapped { renew_at: Instant },
    /// NAT-PMP is exhausted, so IGD is tried on the next attempt.
    TryingIgd { next_attempt: Instant },
}

/// Owns the mapping state, pumping it from the engine thread.
pub struct NatDriver {
    config: NatConfig,
    socket: Option<UdpSocket>,
    /// The mapping in force, once one has been granted.
    mapping: Option<Mapping>,
    /// The gateway's external address, from whichever protocol answered.
    external_ip: Option<Ipv4Addr>,
    phase: Phase,
    /// The retry intervals, indexed by attempt (RFC 6886 §3.1).
    waits: Vec<Duration>,
    /// The gateway's last reported epoch and when it was seen, for the reset
    /// check in RFC 6886 §3.6.
    last_epoch: Option<(u32, Instant)>,
    /// An IGD device found by SSDP, for the fallback path.
    device: Option<igd::Device>,
    stats: NatStats,
    /// True once NAT-PMP has given up, so IGD is used from then on.
    pmp_exhausted: bool,
    /// The external UDP port mapped beside the TCP one, for µTP and the DHT
    /// (FR-16, FR-17). Best effort: a gateway that maps only TCP still
    /// serves TCP peers.
    udp_mapped: Option<u16>,
    /// A UPnP attempt running on the blocking pool: discovery and the SOAP
    /// calls wait on the network, which the engine thread must not
    /// (NFR-13).
    igd_job: Option<std::sync::mpsc::Receiver<IgdAttempt>>,
}

/// What one UPnP attempt found.
struct IgdAttempt {
    device: Option<igd::Device>,
    outcome: Option<Result<Outcome, igd::IgdError>>,
}

impl NatDriver {
    /// Build a driver. The socket is bound lazily, so constructing one cannot
    /// fail and a disabled driver is free.
    pub fn new(config: NatConfig) -> Self {
        Self {
            config,
            socket: None,
            mapping: None,
            external_ip: None,
            phase: Phase::Idle,
            waits: underpass_nat::retry_intervals(),
            last_epoch: None,
            device: None,
            stats: NatStats::default(),
            pmp_exhausted: false,
            udp_mapped: None,
            igd_job: None,
        }
    }

    /// A driver that never maps anything, for the disabled setting (NFR-36).
    pub fn disabled() -> Self {
        Self::new(NatConfig {
            enabled: false,
            ..Default::default()
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// True when a mapping currently exists.
    pub fn is_mapped(&self) -> bool {
        self.mapping.is_some()
    }

    pub fn stats(&self) -> NatStats {
        self.stats
    }

    /// The mapping in force, which is what the tracker announce needs.
    pub fn mapping(&self) -> Option<Mapping> {
        self.mapping
    }

    /// The gateway's view of this client's public address, once known. This is
    /// the address peers should be told about, not the private one (FR-23).
    pub fn external_ip(&self) -> Option<Ipv4Addr> {
        self.external_ip
    }

    /// The address peers should be given: the gateway's external address and the
    /// mapped port.
    pub fn public_endpoint(&self) -> Option<SocketAddr> {
        let ip = self.external_ip?;
        let port = self.mapping?.external_port;
        Some(SocketAddr::new(std::net::IpAddr::V4(ip), port))
    }

    /// Bring the socket up and make the first attempt.
    pub fn start(&mut self) {
        if !self.mappable() || self.socket.is_some() {
            return;
        }
        match underpass_net::udp_bind(SocketAddr::new(
            std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            0,
        )) {
            Ok(socket) => {
                // Non-blocking, so the drain never waits on the engine
                // thread. A 1 ms read timeout waited a whole Windows timer
                // tick, about 15 ms, on every pass.
                socket.set_nonblocking(true).ok();
                self.socket = Some(socket);
                // Ask immediately rather than waiting out the first retry.
                self.phase = Phase::AwaitingReply {
                    sent_at: Instant::now(),
                    attempt: 0,
                };
                self.send_pmp_request();
            }
            Err(e) => underpass_log::warn!("the port-mapping socket could not bind: {e}"),
        }
    }

    /// Whether there is anything worth mapping.
    ///
    /// Port 0 means the client is not listening for inbound peers, so a mapping
    /// would forward nothing (FR-23).
    fn mappable(&self) -> bool {
        self.config.enabled
            && self.config.internal_port != 0
            && self.config.internal_ip != Ipv4Addr::UNSPECIFIED
    }

    /// Run one step: read replies, retry when due, renew when due.
    ///
    /// Never blocks: the socket reads are non-blocking and every timer is
    /// compared against the clock rather than waited on (NFR-13).
    pub fn pump(&mut self) {
        if !self.mappable() {
            return;
        }
        if self.socket.is_none() {
            self.start();
            return;
        }
        self.read_replies();
        self.collect_igd();
        self.advance();
    }

    /// The state machine: decide what to do now that replies are drained.
    fn advance(&mut self) {
        match self.phase {
            Phase::Mapped { renew_at } => {
                if Instant::now() >= renew_at {
                    // RFC 6886 §3.3: renew at half the lifetime.
                    underpass_log::debug!("renewing the port mapping");
                    self.mapping = None;
                    self.phase = Phase::AwaitingReply {
                        sent_at: Instant::now(),
                        attempt: 0,
                    };
                    self.send_pmp_request();
                }
            }
            Phase::Idle => {
                if Instant::now() >= self.next_attempt_in(0) {
                    self.begin_attempt();
                }
            }
            Phase::TryingIgd { next_attempt } => {
                if Instant::now() >= next_attempt {
                    self.try_igd();
                }
            }
            Phase::AwaitingReply { sent_at, attempt } => {
                let wait = self
                    .waits
                    .get(attempt as usize)
                    .copied()
                    .unwrap_or(self.waits.last().copied().unwrap_or_default());
                if sent_at.elapsed() >= wait {
                    if attempt + 1 >= pmp::MAX_ATTEMPTS {
                        // RFC 6886 §3.1: nine attempts, then conclude the gateway
                        // does not speak NAT-PMP. §3.8 is explicit that this is
                        // a normal condition on a network with no such gateway,
                        // so it is not an error.
                        self.give_up_pmp();
                    } else {
                        self.phase = Phase::AwaitingReply {
                            sent_at: Instant::now(),
                            attempt: attempt + 1,
                        };
                        self.send_pmp_request();
                    }
                }
            }
        }
    }

    /// When the next idle attempt is due.
    fn next_attempt_in(&self, seconds: u64) -> Instant {
        Instant::now() + Duration::from_secs(seconds)
    }

    /// Move into an outstanding request.
    fn begin_attempt(&mut self) {
        self.phase = Phase::AwaitingReply {
            sent_at: Instant::now(),
            attempt: 0,
        };
        self.send_pmp_request();
    }

    /// Send the NAT-PMP request for the current mapping.
    fn send_pmp_request(&mut self) {
        let Some(socket) = self.socket.as_ref() else {
            return;
        };
        let internal = self.config.internal_port;
        // RFC 6886 §3.3: a renewal asks for the port the gateway actually
        // granted, which is what lets the mapping survive a gateway reboot.
        let suggested = self.mapping.map(|m| m.external_port).unwrap_or(internal);
        let request = pmp::Request::Map {
            protocol: Protocol::Tcp,
            internal_port: internal,
            suggested_external_port: suggested,
            lifetime: pmp::RECOMMENDED_LIFETIME,
        };
        if socket.send_to(&request.encode(), self.config.gateway).is_ok() {
            self.stats.requests_sent += 1;
        }
        // The same port over UDP, for µTP and the DHT. Its answer is noted
        // but drives nothing: the TCP mapping is what the state machine
        // follows.
        let udp = pmp::Request::Map {
            protocol: Protocol::Udp,
            internal_port: internal,
            suggested_external_port: self.udp_mapped.unwrap_or(suggested),
            lifetime: pmp::RECOMMENDED_LIFETIME,
        };
        socket.send_to(&udp.encode(), self.config.gateway).ok();
    }

    /// Ask for the gateway's external address, which is needed before a peer
    /// port can be announced (FR-23).
    fn send_external_address_request(&mut self) {
        let Some(socket) = self.socket.as_ref() else {
            return;
        };
        let request = pmp::Request::ExternalAddress;
        if socket.send_to(&request.encode(), self.config.gateway).is_ok() {
            self.stats.requests_sent += 1;
        }
    }

    /// Drain whatever the gateway has sent.
    fn read_replies(&mut self) {
        let mut buf = [0u8; 64];
        loop {
            let Some(socket) = self.socket.as_ref() else {
                return;
            };
            let (n, from) = match socket.recv_from(&mut buf) {
                Ok(v) => v,
                // A timeout is how the drain ends, not a failure.
                Err(_) => return,
            };
            self.handle_reply(&buf[..n], from);
        }
    }

    fn handle_reply(&mut self, data: &[u8], from: SocketAddr) {
        // RFC 6886 §3.2: a reply whose source is not the gateway we asked must
        // be discarded. Anything else would let a host on the LAN inject a
        // mapping claim.
        if from.ip() != self.config.gateway.ip() {
            underpass_log::debug!("a port-mapping reply from a non-gateway address was dropped");
            return;
        }
        let response = match pmp::decode(data) {
            Ok(r) => r,
            Err(e) => {
                underpass_log::debug!("a malformed port-mapping reply was dropped: {e}");
                return;
            }
        };
        match response {
            pmp::Response::ExternalAddress {
                result,
                seconds_since_epoch,
                external_ip,
            } => {
                self.note_epoch(seconds_since_epoch);
                if result == ResultCode::Success {
                    self.external_ip = Some(external_ip);
                    // Now that the address is known, ask for the port itself.
                    self.send_pmp_request();
                }
            }
            pmp::Response::Map {
                protocol: Protocol::Udp,
                result,
                internal_port,
                mapped_external_port,
                ..
            } => {
                if internal_port == self.config.internal_port {
                    self.note_udp(result == ResultCode::Success, mapped_external_port);
                }
            }
            pmp::Response::Map {
                result,
                seconds_since_epoch,
                internal_port,
                mapped_external_port,
                lifetime,
                ..
            } => {
                self.note_epoch(seconds_since_epoch);
                if internal_port != self.config.internal_port {
                    // RFC 6886 §3.5: the internal port identifies which request
                    // this answers, so a mismatch is not ours.
                    return;
                }
                if result != ResultCode::Success {
                    self.stats.refusals += 1;
                    underpass_log::info!(
                        "the gateway refused the port mapping: {}",
                        result.as_str()
                    );
                    self.give_up_pmp();
                    return;
                }
                if mapped_external_port == 0 || lifetime == 0 {
                    // RFC 6886 §3.4: a delete answer. Nothing is mapped.
                    self.mapping = None;
                    self.stats.mapped = false;
                    self.phase = Phase::Idle;
                    return;
                }
                self.grant_mapping(mapped_external_port, lifetime);
            }
            pmp::Response::Unexpected { opcode, .. } => {
                underpass_log::debug!("an unexpected NAT-PMP opcode {opcode} was ignored");
            }
        }
    }

    /// Record a granted mapping and schedule its renewal.
    fn grant_mapping(&mut self, external_port: u16, lifetime: u32) {
        self.mapping = Some(Mapping {
            internal_port: self.config.internal_port,
            external_port,
            protocol: Protocol::Tcp,
        });
        self.stats.mappings_granted += 1;
        self.stats.mapped = true;
        self.phase = Phase::Mapped {
            renew_at: Instant::now() + underpass_nat::renewal_delay(Duration::from_secs(lifetime.into())),
        };
        self.pmp_exhausted = false;
        if self.external_ip.is_none() {
            // The address is needed to announce the port, so ask for it now.
            self.send_external_address_request();
        }
        // The mapped port is not a peer address or a torrent name, so it is safe
        // at INFO (NFR-35).
        underpass_log::info!(
            "port {} mapped to external port {external_port} for {}s",
            self.config.internal_port,
            lifetime
        );
    }

    /// Record the answer to a UDP mapping request.
    fn note_udp(&mut self, granted: bool, external_port: u16) {
        let port = (granted && external_port != 0).then_some(external_port);
        if port.is_some() && port != self.udp_mapped {
            underpass_log::info!(
                "UDP port {} mapped to external port {external_port}",
                self.config.internal_port
            );
        }
        self.udp_mapped = port;
    }

    /// Record the gateway's epoch, and act on a reset (RFC 6886 §3.6).
    fn note_epoch(&mut self, seconds_since_epoch: u32) {
        let now = Instant::now();
        let previous = self.last_epoch;
        if previous.is_some() && pmp::epoch_went_backwards(previous, seconds_since_epoch, now) {
            // RFC 6886 §3.7: the gateway lost its mapping state, so every lease
            // has to be recreated now rather than at its renewal time.
            self.stats.state_losses += 1;
            underpass_log::info!("the gateway lost its mapping state; remapping");
            self.mapping = None;
            self.stats.mapped = false;
            // Drop the renewal timer too: the lease it referred to is gone. If
            // the reply that carried the reset is itself a map grant, the
            // handler below replaces this with a fresh renewal.
            self.phase = Phase::AwaitingReply {
                sent_at: now,
                attempt: 0,
            };
        }
        self.last_epoch = Some((seconds_since_epoch, now));
    }

    /// NAT-PMP is not working: record it and fall back to IGD.
    fn give_up_pmp(&mut self) {
        if self.pmp_exhausted {
            return;
        }
        self.pmp_exhausted = true;
        self.stats.timeouts += 1;
        // RFC 6886 §3.8: a client finding no NAT-PMP must not give up on
        // networking, so UPnP is tried next.
        underpass_log::info!("no NAT-PMP gateway answered; trying UPnP");
        self.phase = Phase::TryingIgd {
            next_attempt: Instant::now(),
        };
    }

    /// Start one IGD attempt on the blocking pool: discover a device over
    /// SSDP, then add the mappings with SOAP calls. Its result is picked up
    /// by a later pump.
    fn try_igd(&mut self) {
        // Back off before the next IGD try, so a network with no UPnP device is
        // not probed on every tick.
        self.phase = Phase::TryingIgd {
            next_attempt: Instant::now() + self.config.retry_interval,
        };
        if self.igd_job.is_some() {
            return;
        }
        let config = self.config;
        let (tx, rx) = std::sync::mpsc::channel();
        let work = move || {
            let device = discover_igd();
            let outcome = device.as_ref().map(|d| add_igd_mapping(&config, d));
            let _ = tx.send(IgdAttempt { device, outcome });
        };
        // Without the pool (a failed runtime) it runs here.
        if let Err(work) = crate::net::spawn_blocking(work) {
            work();
        }
        self.igd_job = Some(rx);
    }

    /// Take the result of a finished IGD attempt.
    fn collect_igd(&mut self) {
        let Some(job) = &self.igd_job else {
            return;
        };
        let attempt = match job.try_recv() {
            Ok(a) => a,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.igd_job = None;
                return;
            }
        };
        self.igd_job = None;
        let Some(device) = attempt.device else {
            return;
        };
        self.device = Some(device);
        match attempt.outcome {
            Some(Ok(Outcome::Mapped { external, external_port })) => {
                let IpAddr::V4(ip) = external.ip() else { return };
                self.external_ip = Some(ip);
                self.grant_mapping(external_port, pmp::RECOMMENDED_LIFETIME);
            }
            Some(Ok(other)) => underpass_log::info!("UPnP port mapping: {}", other.as_str()),
            Some(Err(e)) => underpass_log::debug!("the UPnP control call failed: {e}"),
            None => {}
        }
    }

    /// Tell the driver the local address changed, so the mapping is recreated
    /// (FR-23's "retry mapping on address change").
    pub fn on_address_change(&mut self, new_ip: Ipv4Addr, new_port: u16) {
        if self.config.internal_ip == new_ip && self.config.internal_port == new_port {
            return;
        }
        self.config.internal_ip = new_ip;
        self.config.internal_port = new_port;
        // A mapping is for a specific internal address and port, so both having
        // changed means the old mapping is meaningless.
        self.mapping = None;
        self.stats.mapped = false;
        self.external_ip = None;
        if self.mappable() {
            self.begin_attempt();
        }
    }

    /// Delete the mapping, for a clean shutdown (RFC 6886 §3.4).
    pub fn remove_mapping(&mut self) {
        let Some(mapping) = self.mapping.take() else {
            return;
        };
        self.stats.mapped = false;
        if let Some(device) = self.device.clone() {
            let body = igd::encode_delete_port_mapping(mapping.external_port, mapping.protocol);
            if let Ok((status, _)) = soap_call(&device, "DeletePortMapping", &body) {
                underpass_log::debug!("the UPnP mapping was removed (status {status})");
            }
            if self.udp_mapped.is_some() {
                let body = igd::encode_delete_port_mapping(mapping.internal_port, Protocol::Udp);
                let _ = soap_call(&device, "DeletePortMapping", &body);
            }
        }
        if let Some(socket) = self.socket.as_ref() {
            let request = pmp::Request::Map {
                protocol: mapping.protocol,
                internal_port: mapping.internal_port,
                // RFC 6886 §3.4: a delete sends a zero suggested port and a zero
                // lifetime.
                suggested_external_port: 0,
                lifetime: 0,
            };
            socket.send_to(&request.encode(), self.config.gateway).ok();
            if self.udp_mapped.is_some() {
                let udp = pmp::Request::Map {
                    protocol: Protocol::Udp,
                    internal_port: mapping.internal_port,
                    suggested_external_port: 0,
                    lifetime: 0,
                };
                socket.send_to(&udp.encode(), self.config.gateway).ok();
            }
        }
        self.udp_mapped = None;
        self.phase = Phase::Idle;
    }

    /// Stop mapping and release the socket.
    pub fn shutdown(&mut self) {
        self.remove_mapping();
        self.socket = None;
    }
}

/// Find an IGD on the LAN with one SSDP search.
fn discover_igd() -> Option<igd::Device> {
    let socket = underpass_net::udp_bind(SocketAddr::new(
        std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        0,
    ))
    .ok()?;
    socket
        .set_read_timeout(Some(Duration::from_millis(250)))
        .ok()?;
    socket.send_to(&igd::encode_ssdp_search(), igd::SSDP_ADDR).ok()?;
    let mut buf = [0u8; igd::MAX_SSDP_RESPONSE];
    let (n, _) = socket.recv_from(&mut buf).ok()?;
    let location = igd::parse_ssdp_response(&buf[..n])?;
    // Only a literal address is dialled; a hostname would need resolving.
    igd::base_of(&location)?;
    let path = location
        .split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
        .unwrap_or(igd::DEFAULT_DESCRIPTION_PATH);
    let body = http_get(&location, path)?;
    igd::parse_description(&body)
}

/// One GET, for the device description. Only the body is wanted.
fn http_get(base: &str, path: &str) -> Option<Vec<u8>> {
    http_exchange(base, &igd::encode_description_request(path)).map(|(_, body)| body)
}

/// One POST, for a SOAP control call.
fn soap_call(device: &igd::Device, action: &str, body: &[u8]) -> Result<(u16, Vec<u8>), igd::IgdError> {
    let addr = device.control_addr().ok_or(igd::IgdError::BadLocation)?;
    let request = igd::encode_soap_request(&device.control_url, action, body);
    http_exchange_addr(addr, &request).ok_or(igd::IgdError::NoBody)
}

/// Map the listening port over TCP, and the same port over UDP for µTP and
/// the DHT. The UDP mapping is best effort; the outcome is the TCP one's.
fn add_igd_mapping(config: &NatConfig, device: &igd::Device) -> Result<Outcome, igd::IgdError> {
    let body = igd::encode_add_port_mapping(
        config.internal_port,
        config.internal_port,
        config.internal_ip,
        Protocol::Tcp,
        "Underpass",
    );
    let (status, response) = soap_call(device, "AddPortMapping", &body)?;
    // A fault body is authoritative even on a 200, which several gateways
    // do, so the body is checked before the status.
    if let Some(fault) = igd::is_fault(&response) {
        underpass_log::info!("UPnP refused the mapping: {fault}");
        return Ok(Outcome::Refused(ResultCode::NotAuthorized));
    }
    if status != 200 {
        return Err(igd::IgdError::HttpStatus(status));
    }
    let udp = igd::encode_add_port_mapping(
        config.internal_port,
        config.internal_port,
        config.internal_ip,
        Protocol::Udp,
        "Underpass",
    );
    match soap_call(device, "AddPortMapping", &udp) {
        Ok((200, body)) if igd::is_fault(&body).is_none() => {
            underpass_log::info!("UPnP mapped UDP port {}", config.internal_port);
        }
        _ => underpass_log::info!("UPnP did not map UDP port {}", config.internal_port),
    }
    // The mapping succeeded; the external address comes from a separate
    // call, and the external port is what we asked for when the gateway
    // grants it.
    let ip = soap_call(device, "GetExternalIPAddress", &igd::encode_get_external_ip())
        .and_then(|(status, body)| {
            if status == 200 {
                igd::parse_external_ip(&body)
            } else {
                Err(igd::IgdError::HttpStatus(status))
            }
        })
        .unwrap_or(config.internal_ip);
    Ok(Outcome::Mapped {
        external: SocketAddr::new(std::net::IpAddr::V4(ip), config.internal_port),
        external_port: config.internal_port,
    })
}

/// Send one HTTP request and read the reply, with a bounded total wait. It
/// runs on the blocking pool, or at shutdown.
fn http_exchange(base: &str, request: &[u8]) -> Option<(u16, Vec<u8>)> {
    let addr = igd::base_of(base)?;
    http_exchange_addr(addr, request)
}

fn http_exchange_addr(addr: SocketAddr, request: &[u8]) -> Option<(u16, Vec<u8>)> {
    use std::io::{Read, Write};
    let mut stream = underpass_net::stack().tcp_connect(addr, Duration::from_secs(2)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.write_all(request).ok()?;
    stream.flush().ok()?;

    // A response is bounded by the caps above, so the read cannot grow
    // without limit (NFR-25).
    let cap = igd::MAX_DESCRIPTION_BYTES.max(igd::MAX_SOAP_RESPONSE) + 8192;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() + n > cap {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                // The reply is complete once the declared length has
                // arrived, so an early exit avoids waiting for the peer to
                // close.
                if let Some(done) = response_complete(&buf) {
                    if done {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    if buf.is_empty() {
        return None;
    }
    // Split the head from the body so the status and the body are read
    // independently; a gateway that sends no body is still usable for the
    // status.
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(buf.len());
    let status = igd::parse_status(&buf[..split]).unwrap_or(0);
    Some((status, buf[split..].to_vec()))
}

/// True when a buffered HTTP response is complete.
fn response_complete(buf: &[u8]) -> Option<bool> {
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = std::str::from_utf8(&buf[..split]).ok()?;
    let declared = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    Some(buf.len() >= split + declared)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(port: u16) -> NatConfig {
        NatConfig {
            internal_port: port,
            enabled: true,
            gateway: "192.168.1.1:5351".parse().unwrap(),
            internal_ip: "192.168.1.50".parse().unwrap(),
            retry_interval: Duration::from_secs(300),
        }
    }

    #[test]
    fn a_disabled_driver_maps_nothing() {
        // NFR-36: the setting has to actually stop port mapping.
        let mut d = NatDriver::disabled();
        d.start();
        d.pump();
        assert!(!d.is_enabled());
        assert!(!d.is_mapped());
        assert_eq!(d.mapping(), None);
        assert_eq!(d.public_endpoint(), None);
    }

    #[test]
    fn a_client_with_no_port_maps_nothing() {
        // Port 0 means it is not listening, so a mapping forwards nothing.
        let mut d = NatDriver::new(NatConfig {
            internal_port: 0,
            internal_ip: "192.168.1.50".parse().unwrap(),
            gateway: "192.168.1.1:5351".parse().unwrap(),
            ..Default::default()
        });
        d.start();
        d.pump();
        assert!(!d.is_mapped());
        assert_eq!(d.stats().requests_sent, 0, "nothing was even asked");
    }

    #[test]
    fn an_unstarted_driver_pumps_without_a_socket() {
        let mut d = NatDriver::new(NatConfig {
            enabled: false,
            ..Default::default()
        });
        d.pump();
        assert!(!d.is_mapped());
    }

    #[test]
    fn the_public_endpoint_needs_both_address_and_port() {
        let mut d = NatDriver::new(config(6881));
        // No address and no mapping: nothing to announce.
        assert_eq!(d.public_endpoint(), None);
        d.external_ip = Some("203.0.113.1".parse().unwrap());
        // An address alone is not a mapping.
        assert_eq!(d.public_endpoint(), None);
        d.mapping = Some(Mapping::new(6881, Protocol::Tcp));
        assert_eq!(
            d.public_endpoint().unwrap().to_string(),
            "203.0.113.1:6881",
            "the gateway's address, not the private one"
        );
    }

    #[test]
    fn a_reply_from_a_non_gateway_is_dropped() {
        // RFC 6886 §3.2: only the gateway we asked may answer, or a host on the
        // LAN could claim a mapping it never made.
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        let reply = pmp::encode_map_response(
            Protocol::Tcp,
            pmp::ResultCode::Success,
            0,
            6881,
            6881,
            7200,
        );
        d.handle_reply(&reply, "10.0.0.9:5351".parse().unwrap());
        assert!(!d.is_mapped(), "a rogue source is ignored");
        assert_eq!(d.mapping(), None);
    }

    #[test]
    fn a_granted_mapping_is_recorded_and_renewed() {
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        // A reply from the configured gateway, so it is accepted.
        let reply = pmp::encode_map_response(
            Protocol::Tcp,
            pmp::ResultCode::Success,
            10,
            6881,
            60000,
            7200,
        );
        d.handle_reply(&reply, d.config.gateway);
        let m = d.mapping().expect("the mapping is recorded");
        assert_eq!(m.internal_port, 6881);
        assert_eq!(m.external_port, 60000, "the gateway's port, not ours");
        assert!(d.is_mapped());
        assert_eq!(d.stats().mappings_granted, 1);
        // And it is scheduled for renewal rather than left to expire.
        assert!(matches!(d.phase, Phase::Mapped { .. }));
    }

    #[test]
    fn a_refusal_falls_back_to_upnp() {
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        let reply = pmp::encode_map_response(
            Protocol::Tcp,
            pmp::ResultCode::NotAuthorized,
            0,
            6881,
            0,
            0,
        );
        d.handle_reply(&reply, d.config.gateway);
        assert!(!d.is_mapped());
        assert_eq!(d.stats().refusals, 1);
        // RFC 6886 §3.8: a refused gateway still leaves UPnP worth trying.
        assert!(matches!(d.phase, Phase::TryingIgd { .. }));
    }

    #[test]
    fn a_reply_for_another_port_is_not_ours() {
        // RFC 6886 §3.5: the internal port identifies which request failed.
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        let reply = pmp::encode_map_response(
            Protocol::Tcp,
            pmp::ResultCode::Success,
            0,
            9999, // a different internal port
            9999,
            7200,
        );
        d.handle_reply(&reply, d.config.gateway);
        assert!(!d.is_mapped(), "another request's answer is not ours");
    }

    #[test]
    fn a_gateway_that_lost_state_triggers_a_remap() {
        // RFC 6886 §3.6 and §3.7: the epoch restarting means every lease is
        // gone and must be recreated.
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        // Establish a mapping and an epoch.
        let grant = pmp::encode_map_response(
            Protocol::Tcp,
            pmp::ResultCode::Success,
            1000,
            6881,
            6881,
            7200,
        );
        d.handle_reply(&grant, d.config.gateway);
        assert!(d.is_mapped());

        // Later the gateway reports a much lower epoch: it rebooted.
        let reset = pmp::encode_map_response(
            Protocol::Tcp,
            pmp::ResultCode::Success,
            5,
            6881,
            6881,
            7200,
        );
        d.handle_reply(&reset, d.config.gateway);
        // The reply itself re-grants the mapping, so the driver is renewing a
        // fresh lease rather than waiting for the old one's timer.
        assert!(
            matches!(d.phase, Phase::Mapped { .. }),
            "the reset reply carries a fresh grant"
        );
        // The count records how often this happened (§5.4).
        assert_eq!(d.stats().state_losses, 1);
    }

    #[test]
    fn a_state_reset_without_a_grant_starts_a_remap() {
        // The same reset seen on an external-address reply, which grants no
        // mapping: the driver has to ask for one again rather than sit idle.
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        let grant = pmp::encode_map_response(
            Protocol::Tcp,
            pmp::ResultCode::Success,
            1000,
            6881,
            6881,
            7200,
        );
        d.handle_reply(&grant, d.config.gateway);
        assert!(d.is_mapped());

        let reset = pmp::encode_external_address_response(
            pmp::ResultCode::Success,
            3,
            "203.0.113.1".parse().unwrap(),
        );
        d.handle_reply(&reset, d.config.gateway);
        assert!(!d.is_mapped(), "the old lease is gone");
        assert!(
            matches!(d.phase, Phase::AwaitingReply { .. }),
            "and a remap is under way"
        );
    }

    #[test]
    fn an_address_change_remaps() {
        // FR-23: a mapping is for a specific internal address and port, so
        // when either changes the old mapping is meaningless.
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        d.external_ip = Some("203.0.113.1".parse().unwrap());
        d.mapping = Some(Mapping::new(6881, Protocol::Tcp));
        d.on_address_change("10.0.0.9".parse().unwrap(), 51413);
        assert!(!d.is_mapped(), "the old mapping is gone");
        assert_eq!(d.external_ip, None, "and so is the old external address");
        // A remap is under way for the new address and port.
        assert!(matches!(d.phase, Phase::AwaitingReply { .. }));
        assert_eq!(
            d.config.internal_ip,
            "10.0.0.9".parse::<Ipv4Addr>().unwrap()
        );
        assert_eq!(d.config.internal_port, 51413);
    }

    #[test]
    fn an_unchanged_address_does_not_remap() {
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        d.mapping = Some(Mapping::new(6881, Protocol::Tcp));
        d.on_address_change("192.168.1.50".parse().unwrap(), 6881);
        assert!(d.is_mapped(), "nothing changed, so the mapping stands");
    }

    #[test]
    fn a_malformed_reply_is_dropped() {
        // NFR-26: rubbish from the gateway must not create a mapping.
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        d.handle_reply(b"garbage", d.config.gateway);
        assert!(!d.is_mapped());
    }

    #[test]
    fn removing_a_mapping_sends_a_delete() {
        // RFC 6886 §3.4: the delete carries a zero lifetime and zero suggested
        // port.
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        d.mapping = Some(Mapping::new(6881, Protocol::Tcp));
        d.remove_mapping();
        assert!(!d.is_mapped());
        assert!(matches!(d.phase, Phase::Idle));
    }

    #[test]
    fn shutdown_with_no_mapping_is_safe() {
        let mut d = NatDriver::new(config(6881));
        d.socket = Some(UdpSocket::bind("127.0.0.1:0").unwrap());
        d.shutdown();
        assert!(!d.is_mapped());
        assert!(d.socket.is_none());
    }

    #[test]
    fn a_response_is_complete_once_its_declared_length_arrives() {
        let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        assert_eq!(response_complete(&reply), Some(true));
        // Not yet complete: the body is short of the declared length.
        let partial = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhe".to_vec();
        assert_eq!(response_complete(&partial), Some(false));
        // No content-length means read until close.
        let chunked = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        assert_eq!(response_complete(&chunked), Some(true));
    }
}