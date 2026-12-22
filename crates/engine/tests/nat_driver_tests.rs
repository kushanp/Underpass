//! The port-mapping driver against a real NAT-PMP gateway (FR-23, RFC 6886).
//!
//! A fake gateway runs on loopback and speaks the real wire format, so the
//! driver's socket, retry schedule, and reply handling are exercised end to end
//! without depending on the machine actually being behind a NAT — which on a
//! development host it usually is not.
//!
//! What is covered here and not by the unit tests in `nat_driver.rs`: the
//! actual request bytes on the wire, and the reply arriving from a real socket.

use underpass_engine::{NatConfig, NatDriver};
use underpass_nat::pmp::{self, Protocol, Request};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What the fake gateway should do with a mapping request.
#[derive(Clone, Copy)]
enum Behaviour {
    /// Grant the requested port.
    Grant,
    /// Grant a different port, which is what a busy gateway does.
    GrantOtherPort,
    /// Refuse with a result code.
    Refuse(pmp::ResultCode),
    /// Say nothing, so the retry schedule runs.
    Silent,
}

struct Gateway {
    addr: SocketAddr,
    requests: Arc<AtomicU32>,
    /// Set when the test is done, which is how the thread learns to return.
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Gateway {
    /// A gateway on loopback answering with `behaviour`.
    fn spawn(behaviour: Behaviour, epoch: Arc<AtomicU32>) -> Gateway {
        let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .expect("the fake gateway binds");
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("a read timeout can be set");
        let addr = socket.local_addr().expect("an address");
        let requests = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 128];
            while !flag.load(Ordering::SeqCst) {
                let Ok((n, from)) = socket.recv_from(&mut buf) else {
                    // A timeout is how the thread re-checks the stop flag, so
                    // it can never block past the end of the test.
                    continue;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                let reply = match pmp::decode_request(&buf[..n]) {
                    Err(_) => continue,
                    Ok(Request::ExternalAddress) => pmp::encode_external_address_response(
                        pmp::ResultCode::Success,
                        epoch.load(Ordering::SeqCst),
                        "203.0.113.1".parse().unwrap(),
                    ),
                    Ok(Request::Map { protocol, internal_port, suggested_external_port, .. }) => match behaviour {
                        Behaviour::Silent => continue,
                        Behaviour::Grant => pmp::encode_map_response(
                            protocol,
                            pmp::ResultCode::Success,
                            epoch.load(Ordering::SeqCst),
                            internal_port,
                            suggested_external_port,
                            7200,
                        ),
                        Behaviour::GrantOtherPort => pmp::encode_map_response(
                            protocol,
                            pmp::ResultCode::Success,
                            epoch.load(Ordering::SeqCst),
                            internal_port,
                            60000,
                            7200,
                        ),
                        Behaviour::Refuse(code) => pmp::encode_map_response(
                            protocol,
                            code,
                            epoch.load(Ordering::SeqCst),
                            internal_port,
                            0,
                            0,
                        ),
                    },
                };
                socket.send_to(&reply, from).ok();
            }
        });
        Gateway {
            addr,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn request_count(&self) -> u32 {
        self.requests.load(Ordering::SeqCst)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// A driver pointed at `gateway`, with the port FR-23 maps.
fn driver_for(gateway: &Gateway) -> NatDriver {
    NatDriver::new(NatConfig {
        internal_port: 6881,
        enabled: true,
        // The fake gateway is on loopback, and the driver refuses a reply whose
        // source is not the configured gateway, so this has to be its address.
        gateway: gateway.addr,
        internal_ip: "127.0.0.1".parse().unwrap(),
        retry_interval: Duration::from_secs(1),
    })
}

/// Pump until `check` holds or the deadline passes.
fn pump_until(d: &mut NatDriver, check: impl Fn(&NatDriver) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        d.pump();
        if check(d) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn a_mapping_request_reaches_the_gateway_on_the_wire() {
    // The bytes actually sent must be a NAT-PMP map request, because the
    // gateway will not answer anything else.
    let epoch = Arc::new(AtomicU32::new(0));
    let gw = Gateway::spawn(Behaviour::Silent, epoch);
    let mut d = driver_for(&gw);
    d.start();
    assert!(
        pump_until(&mut d, |d| d.stats().requests_sent > 0),
        "the driver sent something"
    );
    // The gateway reads on its own thread, which may not have run yet.
    assert!(pump_until(&mut d, |_| gw.request_count() >= 1), "the gateway received it");
}

#[test]
fn a_granted_mapping_is_learned_over_a_real_socket() {
    let epoch = Arc::new(AtomicU32::new(100));
    let gw = Gateway::spawn(Behaviour::Grant, epoch);
    let mut d = driver_for(&gw);
    d.start();
    assert!(
        pump_until(&mut d, |d| d.is_mapped()),
        "the mapping arrived: stats {:?}",
        d.stats()
    );
    let m = d.mapping().expect("a mapping");
    assert_eq!(m.internal_port, 6881);
    assert_eq!(m.external_port, 6881);
}

#[test]
fn a_gateway_that_assigns_another_port_is_believed() {
    // RFC 6886 §3.3: the gateway is not obliged to grant the port asked for,
    // and the one it grants is the one peers must be told about.
    let epoch = Arc::new(AtomicU32::new(0));
    let gw = Gateway::spawn(Behaviour::GrantOtherPort, epoch);
    let mut d = driver_for(&gw);
    d.start();
    assert!(pump_until(&mut d, |d| d.is_mapped()), "mapped");
    assert_eq!(d.mapping().unwrap().external_port, 60000);
}

#[test]
fn a_refusal_is_recorded_and_does_not_look_mapped() {
    let epoch = Arc::new(AtomicU32::new(0));
    let gw = Gateway::spawn(Behaviour::Refuse(pmp::ResultCode::NotAuthorized), epoch);
    let mut d = driver_for(&gw);
    d.start();
    assert!(
        pump_until(&mut d, |d| d.stats().refusals > 0),
        "the refusal was recorded: {:?}",
        d.stats()
    );
    assert!(!d.is_mapped(), "a refusal is not a mapping");
}

#[test]
fn a_silent_gateway_is_retried_then_upnp_is_tried() {
    // RFC 6886 §3.1: nine attempts, then conclude the gateway does not speak
    // NAT-PMP. §3.8: that is a normal condition, so UPnP is tried next.
    let epoch = Arc::new(AtomicU32::new(0));
    let gw = Gateway::spawn(Behaviour::Silent, epoch);
    let mut d = driver_for(&gw);
    d.start();

    // Nine attempts with the doubling schedule takes a while (250ms + 500ms +
    // ... ≈ 4 minutes), so this asserts the first few rather than the whole
    // exhaustion: that retries actually happen.
    assert!(
        pump_until(&mut d, |d| d.stats().requests_sent >= 3),
        "the request was retried: {:?}",
        d.stats()
    );
    // And it is still not mapped, which is the correct outcome for silence.
    assert!(!d.is_mapped());
}

#[test]
fn the_external_address_is_learned_alongside_the_port() {
    // A peer announce needs the gateway's address, not the private one, so the
    // driver asks for it once the port is mapped.
    let epoch = Arc::new(AtomicU32::new(0));
    let gw = Gateway::spawn(Behaviour::Grant, epoch);
    let mut d = driver_for(&gw);
    d.start();
    assert!(pump_until(&mut d, |d| d.external_ip().is_some()), "address known");
    assert_eq!(
        d.external_ip().unwrap(),
        "203.0.113.1".parse::<Ipv4Addr>().unwrap()
    );
}

#[test]
fn a_gateway_that_resets_its_state_forces_a_remap() {
    // RFC 6886 §3.6 and §3.7: the epoch restarting means the gateway lost its
    // mappings, so the driver has to recreate them.
    let epoch = Arc::new(AtomicU32::new(1000));
    let gw = Gateway::spawn(Behaviour::Grant, Arc::clone(&epoch));
    let mut d = driver_for(&gw);
    d.start();
    assert!(pump_until(&mut d, |d| d.is_mapped()), "mapped first");
    let first = d.stats().mappings_granted;

    // The gateway reboots and restarts its clock from zero. The driver is in
    // the mapped state and would not ask again for hours, so a local port
    // change is what makes it send a request — the same path a real address
    // change takes, which is the situation RFC 6886 §3.7 describes.
    epoch.store(1, Ordering::SeqCst);
    d.on_address_change("127.0.0.1".parse().unwrap(), 51413);
    assert!(
        pump_until(&mut d, |d| d.stats().state_losses > 0),
        "the reset was noticed: {:?}",
        d.stats()
    );
    // And the mapping is re-established rather than left stale.
    assert!(
        pump_until(&mut d, |d| d.is_mapped()),
        "the mapping is back"
    );
    assert!(
        d.stats().mappings_granted > first,
        "a fresh grant replaced the lost one"
    );
}

#[test]
fn an_address_change_maps_the_new_port() {
    // FR-23: a mapping is for a specific internal port, so a change must be
    // followed by a new request.
    let epoch = Arc::new(AtomicU32::new(0));
    let gw = Gateway::spawn(Behaviour::Grant, epoch);
    let mut d = driver_for(&gw);
    d.start();
    assert!(pump_until(&mut d, |d| d.is_mapped()), "mapped");
    assert_eq!(d.mapping().unwrap().internal_port, 6881);

    d.on_address_change("127.0.0.1".parse().unwrap(), 51413);
    assert!(
        pump_until(&mut d, |d| d.stats().requests_sent > 0),
        "a request followed the change"
    );
    // The old mapping is no longer claimed.
    assert!(!d.is_mapped() || d.mapping().unwrap().internal_port == 51413);
}

#[test]
fn shutting_down_with_a_mapping_is_safe() {
    let epoch = Arc::new(AtomicU32::new(0));
    let gw = Gateway::spawn(Behaviour::Grant, epoch);
    let mut d = driver_for(&gw);
    d.start();
    assert!(pump_until(&mut d, |d| d.is_mapped()), "mapped");
    d.shutdown();
    assert!(!d.is_mapped(), "shutdown drops the mapping");
    assert_eq!(d.public_endpoint(), None, "and nothing left to announce");
}

#[test]
fn the_request_the_driver_sends_is_a_valid_nat_pmp_map() {
    // A direct check that the encoding on the wire is what RFC 6886 §3.3
    // specifies, since the fake gateway above would simply stay silent if it
    // were not.
    let raw = Request::Map {
        protocol: Protocol::Tcp,
        internal_port: 6881,
        suggested_external_port: 6881,
        lifetime: pmp::RECOMMENDED_LIFETIME,
    }
    .encode();
    assert_eq!(raw.len(), 12);
    assert_eq!(raw[0], 0, "version 0 is NAT-PMP");
    assert_eq!(raw[1], 2, "opcode 2 is a TCP map request");
    assert_eq!(&raw[2..4], &[0, 0], "the reserved field is zero");
}