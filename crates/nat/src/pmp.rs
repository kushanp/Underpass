//! NAT Port Mapping Protocol (RFC 6886), the NAT gateway's own way of being
//! asked for an inbound port mapping (FR-23).
//!
//! NAT-PMP is deliberately tiny: every packet is a 1-byte version, a 1-byte
//! opcode, and then the fields that operation needs. There is no session, no
//! transaction id, and no authentication, which is why every response has to be
//! self-describing.
//!
//! ```text
//! external-address request   [0, 0]
//! external-address response  [0, 128, result u16, epoch u32, addr 4 bytes]
//!
//! map request                [0, op, reserved u16, internal u16,
//!                             suggested external u16, lifetime u32]
//! map response               [0, 128+op, result u16, epoch u32,
//!                             internal u16, mapped external u16, lifetime u32]
//! ```
//!
//! Opcodes 0–127 are requests and 128–255 are the matching responses. Numbers
//! larger than a byte are in network byte order, while the gateway's external
//! address is four raw octets (RFC 6886 §3).

use std::net::Ipv4Addr;

/// The version this client speaks. RFC 6886 §3: version 0 is NAT-PMP, 2 is PCP.
pub const VERSION: u8 = 0;

/// The port a gateway serves requests on (RFC 6886 §3.1).
pub const GATEWAY_PORT: u16 = 5351;
/// The port a gateway multicasts address changes on (RFC 6886 §3.2.1).
pub const ANNOUNCE_PORT: u16 = 5350;
/// The group a gateway multicasts address changes to (RFC 6886 §3.2.1).
pub const ANNOUNCE_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 1);

/// The lifetime RFC 6886 §3.3 recommends asking for: two hours.
pub const RECOMMENDED_LIFETIME: u32 = 7200;

/// The first retransmission interval (RFC 6886 §3.1: 250 ms).
pub const FIRST_RETRY: std::time::Duration = std::time::Duration::from_millis(250);
/// RFC 6886 §3.1 gives up after the ninth attempt.
pub const MAX_ATTEMPTS: u32 = 9;

/// The longest response the protocol defines: a map response.
pub const MAX_RESPONSE_BYTES: usize = 16;

/// Which transport a mapping is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Udp,
    Tcp,
}

impl Protocol {
    fn opcode(self) -> u8 {
        match self {
            Protocol::Udp => 1,
            Protocol::Tcp => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Udp => "UDP",
            Protocol::Tcp => "TCP",
        }
    }
}

/// A request to the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Opcode 0: ask for the gateway's external address.
    ExternalAddress,
    /// Opcodes 1 and 2: ask for, renew, or (at lifetime 0) delete a mapping.
    Map {
        protocol: Protocol,
        internal_port: u16,
        /// Zero asks the gateway to pick. A renewal sends back the port the
        /// gateway previously assigned, which is what lets the mapping survive
        /// a gateway reboot (RFC 6886 §3.3).
        suggested_external_port: u16,
        /// Zero deletes the mapping (RFC 6886 §3.4).
        lifetime: u32,
    },
}

impl Request {
    /// Encode the request as it goes on the wire.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Request::ExternalAddress => vec![VERSION, 0],
            Request::Map {
                protocol,
                internal_port,
                suggested_external_port,
                lifetime,
            } => {
                let mut out = Vec::with_capacity(12);
                out.push(VERSION);
                out.push(protocol.opcode());
                // Reserved, which RFC 6886 §3.3 says must be zero on
                // transmission and ignored on reception.
                out.extend_from_slice(&0u16.to_be_bytes());
                out.extend_from_slice(&internal_port.to_be_bytes());
                out.extend_from_slice(&suggested_external_port.to_be_bytes());
                out.extend_from_slice(&lifetime.to_be_bytes());
                out
            }
        }
    }
}

/// A gateway's result code (RFC 6886 §3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultCode {
    Success,
    UnsupportedVersion,
    NotAuthorized,
    NetworkFailure,
    OutOfResources,
    UnsupportedOpcode,
    /// RFC 6886 §3.5 requires treating an unrecognised code as a fatal error
    /// for the request rather than guessing.
    Other(u16),
}

impl ResultCode {
    fn from_u16(v: u16) -> Self {
        match v {
            0 => ResultCode::Success,
            1 => ResultCode::UnsupportedVersion,
            2 => ResultCode::NotAuthorized,
            3 => ResultCode::NetworkFailure,
            4 => ResultCode::OutOfResources,
            5 => ResultCode::UnsupportedOpcode,
            other => ResultCode::Other(other),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ResultCode::Success => "success",
            ResultCode::UnsupportedVersion => "unsupported version",
            ResultCode::NotAuthorized => "not authorized",
            ResultCode::NetworkFailure => "network failure",
            ResultCode::OutOfResources => "out of resources",
            ResultCode::UnsupportedOpcode => "unsupported opcode",
            ResultCode::Other(_) => "unknown result",
        }
    }
}

/// A decoded response from the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Response {
    /// Opcode 128: the gateway's external IPv4 address.
    ExternalAddress {
        result: ResultCode,
        seconds_since_epoch: u32,
        /// Undefined unless `result` is success, so it is only meaningful then.
        external_ip: Ipv4Addr,
    },
    /// Opcode 129 or 130: the outcome of a mapping request.
    Map {
        /// Which protocol the mapping is for: opcode 129 is UDP, 130 TCP.
        protocol: Protocol,
        result: ResultCode,
        seconds_since_epoch: u32,
        /// Echoed from the request, which is how a client identifies which of
        /// its outstanding requests failed (RFC 6886 §3.5).
        internal_port: u16,
        /// Zero when no mapping was created.
        mapped_external_port: u16,
        /// The lifetime the gateway actually granted, which it may shorten
        /// (RFC 6886 §3.3).
        lifetime: u32,
    },
    /// A response to an opcode this client did not send.
    Unexpected { opcode: u8, result: ResultCode },
}

impl Response {
    pub fn result(&self) -> ResultCode {
        match self {
            Response::ExternalAddress { result, .. } | Response::Map { result, .. } => *result,
            Response::Unexpected { result, .. } => *result,
        }
    }

    pub fn is_success(&self) -> bool {
        self.result() == ResultCode::Success
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PmpError {
    #[error("the packet is {0} bytes, too short to be a NAT-PMP response")]
    TooShort(usize),
    #[error("the packet is {0} bytes, longer than any NAT-PMP response")]
    TooLong(usize),
    #[error("version {0} is not NAT-PMP")]
    UnsupportedVersion(u8),
    #[error("opcode {0} is a request, not a response")]
    IsRequest(u8),
    #[error("opcode {0} is a response, not a request")]
    IsResponse(u8),
    #[error("opcode {0} is not supported by this client")]
    UnsupportedOpcode(u8),
}

/// Decode a gateway response.
///
/// Every packet carries the version and a 16-bit result code, so a packet
/// shorter than that is refused before any field is read. There is no upper
/// bound in RFC 6886 beyond the largest defined response, so anything longer
/// is a protocol violation rather than a message to try to parse.
pub fn decode(payload: &[u8]) -> Result<Response, PmpError> {
    // Two bytes are enough to tell a request from a response and to check the
    // version, so those are checked before any length requirement. A gateway
    // echoing a request back, or speaking PCP, is then named precisely rather
    // than reported as merely short.
    if payload.len() < 2 {
        return Err(PmpError::TooShort(payload.len()));
    }
    let version = payload[0];
    if version != VERSION {
        return Err(PmpError::UnsupportedVersion(version));
    }
    let opcode = payload[1];
    // RFC 6886 §3: an opcode of 128 or more is a response, below is a request.
    if opcode < 128 {
        return Err(PmpError::IsRequest(opcode));
    }
    // The shortest possible response is version, opcode, and a 16-bit result.
    if payload.len() < 4 {
        return Err(PmpError::TooShort(payload.len()));
    }
    // A gateway cannot usefully send more than the longest defined response.
    if payload.len() > MAX_RESPONSE_BYTES {
        return Err(PmpError::TooLong(payload.len()));
    }
    let result = ResultCode::from_u16(u16::from_be_bytes([payload[2], payload[3]]));

    match opcode {
        128 => {
            // External address: result, epoch, 4 address octets.
            if payload.len() < 12 {
                return Err(PmpError::TooShort(payload.len()));
            }
            let seconds_since_epoch = read_u32(payload, 4);
            // RFC 6886 §3.2: the address is undefined when the result is
            // non-zero, and must be ignored on reception.
            let external_ip = if result == ResultCode::Success {
                Ipv4Addr::new(payload[8], payload[9], payload[10], payload[11])
            } else {
                Ipv4Addr::UNSPECIFIED
            };
            Ok(Response::ExternalAddress {
                result,
                seconds_since_epoch,
                external_ip,
            })
        }
        129 | 130 => {
            if payload.len() < 16 {
                return Err(PmpError::TooShort(payload.len()));
            }
            Ok(Response::Map {
                protocol: if opcode == 129 { Protocol::Udp } else { Protocol::Tcp },
                result,
                seconds_since_epoch: read_u32(payload, 4),
                internal_port: u16::from_be_bytes([payload[8], payload[9]]),
                mapped_external_port: u16::from_be_bytes([payload[10], payload[11]]),
                lifetime: read_u32(payload, 12),
            })
        }
        other => Ok(Response::Unexpected { opcode: other, result }),
    }
}

/// Decode a client request.
///
/// [`decode`] handles the response direction and deliberately refuses anything
/// with an opcode below 128. This is the other direction, needed by a gateway
/// and by the tests that stand in for one; keeping it separate means a client
/// can never mistake a request for an answer.
pub fn decode_request(payload: &[u8]) -> Result<Request, PmpError> {
    if payload.len() < 2 {
        return Err(PmpError::TooShort(payload.len()));
    }
    let version = payload[0];
    if version != VERSION {
        return Err(PmpError::UnsupportedVersion(version));
    }
    let opcode = payload[1];
    // The top bit set means this is a response, not a request.
    if opcode >= 128 {
        return Err(PmpError::IsResponse(opcode));
    }
    match opcode {
        0 => Ok(Request::ExternalAddress),
        1 | 2 => {
            // version, opcode, reserved, internal, suggested, lifetime.
            if payload.len() < 12 {
                return Err(PmpError::TooShort(payload.len()));
            }
            Ok(Request::Map {
                protocol: if opcode == 1 {
                    Protocol::Udp
                } else {
                    Protocol::Tcp
                },
                internal_port: u16::from_be_bytes([payload[4], payload[5]]),
                suggested_external_port: u16::from_be_bytes([payload[6], payload[7]]),
                lifetime: read_u32(payload, 8),
            })
        }
        other => Err(PmpError::UnsupportedOpcode(other)),
    }
}

fn read_u32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// Build an external-address response, for tests and for a fake gateway.
pub fn encode_external_address_response(
    result: ResultCode,
    seconds_since_epoch: u32,
    external_ip: Ipv4Addr,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    out.push(VERSION);
    out.push(128);
    out.extend_from_slice(&result_code_to_u16(result).to_be_bytes());
    out.extend_from_slice(&seconds_since_epoch.to_be_bytes());
    out.extend_from_slice(&external_ip.octets());
    out
}

/// Build a map response, for tests and for a fake gateway.
pub fn encode_map_response(
    protocol: Protocol,
    result: ResultCode,
    seconds_since_epoch: u32,
    internal_port: u16,
    mapped_external_port: u16,
    lifetime: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.push(VERSION);
    out.push(128 + protocol.opcode());
    out.extend_from_slice(&result_code_to_u16(result).to_be_bytes());
    out.extend_from_slice(&seconds_since_epoch.to_be_bytes());
    out.extend_from_slice(&internal_port.to_be_bytes());
    out.extend_from_slice(&mapped_external_port.to_be_bytes());
    out.extend_from_slice(&lifetime.to_be_bytes());
    out
}

fn result_code_to_u16(r: ResultCode) -> u16 {
    match r {
        ResultCode::Success => 0,
        ResultCode::UnsupportedVersion => 1,
        ResultCode::NotAuthorized => 2,
        ResultCode::NetworkFailure => 3,
        ResultCode::OutOfResources => 4,
        ResultCode::UnsupportedOpcode => 5,
        ResultCode::Other(v) => v,
    }
}

/// Whether a failure should stop further attempts.
///
/// RFC 6886 §3.1 lets the client stop early on ICMP Port Unreachable, and
/// §3.8 is explicit that a gateway with NAT disabled answers with an error
/// rather than silence, so a definite error answer ends the attempt sequence
/// rather than waiting out nine timeouts.
pub fn is_definitive_failure(r: ResultCode) -> bool {
    !matches!(r, ResultCode::Success)
}

/// RFC 6886 §3.6: a gateway that reset its state restarts its clock from zero.
///
/// The client keeps the epoch and the moment it was observed, and reports a
/// reset when the new value is more than 2 seconds below the conservative
/// estimate of where it should now be.
pub fn epoch_went_backwards(
    previous: Option<(u32, std::time::Instant)>,
    observed: u32,
    now: std::time::Instant,
) -> bool {
    let Some((last_value, last_seen)) = previous else {
        return false;
    };
    // The estimate advances by 7/8 of the elapsed time (RFC 6886 §3.6).
    let elapsed = now.saturating_duration_since(last_seen).as_secs_f64();
    let estimate = last_value as f64 + elapsed * 7.0 / 8.0;
    observed as f64 + 2.0 < estimate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_external_address_request_is_two_bytes() {
        // RFC 6886 §3.2: the whole request is version and opcode.
        assert_eq!(Request::ExternalAddress.encode(), vec![0, 0]);
    }

    #[test]
    fn a_map_request_matches_the_rfc6886_layout() {
        // RFC 6886 §3.3: version, opcode, reserved, internal, suggested
        // external, lifetime — all multi-byte fields big-endian.
        let raw = Request::Map {
            protocol: Protocol::Tcp,
            internal_port: 6881,
            suggested_external_port: 6881,
            lifetime: RECOMMENDED_LIFETIME,
        }
        .encode();
        assert_eq!(raw.len(), 12);
        assert_eq!(raw[0], 0, "version");
        assert_eq!(raw[1], 2, "TCP map opcode");
        assert_eq!(&raw[2..4], &[0, 0], "reserved is zero on transmission");
        assert_eq!(&raw[4..6], &6881u16.to_be_bytes(), "internal port");
        assert_eq!(&raw[6..8], &6881u16.to_be_bytes(), "suggested external");
        assert_eq!(&raw[8..12], &RECOMMENDED_LIFETIME.to_be_bytes(), "lifetime");
    }

    #[test]
    fn udp_and_tcp_have_their_own_opcodes() {
        for (protocol, opcode) in [(Protocol::Udp, 1u8), (Protocol::Tcp, 2u8)] {
            let raw = Request::Map {
                protocol,
                internal_port: 1,
                suggested_external_port: 0,
                lifetime: 0,
            }
            .encode();
            assert_eq!(raw[1], opcode, "{protocol:?} opcode");
        }
    }

    #[test]
    fn an_external_address_response_round_trips() {
        // RFC 6886 §3.2's response layout, with 203.0.113.7 as the address.
        let raw = encode_external_address_response(ResultCode::Success, 1234, "203.0.113.7".parse().unwrap());
        assert_eq!(raw.len(), 12);
        let r = decode(&raw).unwrap();
        assert_eq!(
            r,
            Response::ExternalAddress {
                result: ResultCode::Success,
                seconds_since_epoch: 1234,
                external_ip: "203.0.113.7".parse().unwrap(),
            }
        );
        assert!(r.is_success());
    }

    #[test]
    fn a_map_response_round_trips() {
        // RFC 6886 §3.3's response layout: the gateway may hand back a port
        // other than the one suggested.
        let raw = encode_map_response(
            Protocol::Tcp,
            ResultCode::Success,
            42,
            6881,
            50000,
            7200,
        );
        assert_eq!(raw.len(), 16);
        let r = decode(&raw).unwrap();
        assert_eq!(
            r,
            Response::Map {
                protocol: Protocol::Tcp,
                result: ResultCode::Success,
                seconds_since_epoch: 42,
                internal_port: 6881,
                mapped_external_port: 50000,
                lifetime: 7200,
            }
        );
    }

    #[test]
    fn a_deleted_mapping_answers_with_zero_port_and_lifetime() {
        // RFC 6886 §3.4: a successful delete echoes 0 for both.
        let raw = encode_map_response(Protocol::Tcp, ResultCode::Success, 1, 6881, 0, 0);
        match decode(&raw).unwrap() {
            Response::Map {
                mapped_external_port,
                lifetime,
                ..
            } => {
                assert_eq!(mapped_external_port, 0);
                assert_eq!(lifetime, 0);
            }
            other => panic!("expected a map response, got {other:?}"),
        }
    }

    #[test]
    fn every_result_code_decodes() {
        for (code, expected) in [
            (0u16, ResultCode::Success),
            (1, ResultCode::UnsupportedVersion),
            (2, ResultCode::NotAuthorized),
            (3, ResultCode::NetworkFailure),
            (4, ResultCode::OutOfResources),
            (5, ResultCode::UnsupportedOpcode),
        ] {
            let raw = encode_map_response(Protocol::Udp, expected, 0, 1, 0, 0);
            assert_eq!(decode(&raw).unwrap().result(), expected, "code {code}");
        }
    }

    #[test]
    fn an_unknown_result_code_is_a_fatal_error() {
        // RFC 6886 §3.5: undefined codes must be treated as fatal for the
        // request rather than guessed at.
        let raw = encode_map_response(Protocol::Udp, ResultCode::Other(99), 0, 1, 0, 0);
        let r = decode(&raw).unwrap();
        assert_eq!(r.result(), ResultCode::Other(99));
        assert!(!r.is_success());
        assert!(
            is_definitive_failure(r.result()),
            "an unknown code stops the attempt sequence"
        );
    }

    #[test]
    fn the_address_is_ignored_when_the_result_is_not_success() {
        // RFC 6886 §3.2: the address is undefined on an error and must be
        // ignored on reception, so a gateway that leaves stale bytes there
        // cannot make us believe a mapping worked.
        let raw = encode_external_address_response(
            ResultCode::NetworkFailure,
            5,
            "1.2.3.4".parse().unwrap(),
        );
        match decode(&raw).unwrap() {
            Response::ExternalAddress {
                result, external_ip, ..
            } => {
                assert_eq!(result, ResultCode::NetworkFailure);
                assert_eq!(external_ip, Ipv4Addr::UNSPECIFIED, "undefined, so zeroed");
            }
            other => panic!("expected an external address response, got {other:?}"),
        }
    }

    #[test]
    fn a_truncated_response_is_refused() {
        // NFR-26: a short packet is dropped rather than read past the end.
        assert!(matches!(decode(&[]), Err(PmpError::TooShort(0))));
        assert!(matches!(decode(&[0, 128]), Err(PmpError::TooShort(2))));
        // A map response cut short is refused even though the opcode is right.
        let short = &encode_map_response(Protocol::Udp, ResultCode::Success, 0, 1, 0, 0)[..12];
        assert!(matches!(decode(short), Err(PmpError::TooShort(12))));
    }

    #[test]
    fn an_oversized_response_is_refused() {
        // A gateway cannot usefully send more than the longest defined
        // response, so this is a protocol violation. The opcode is a valid
        // response opcode so the length is what is actually being tested.
        let over = MAX_RESPONSE_BYTES + 1;
        let mut big = vec![0u8; over];
        big[1] = 128;
        assert!(matches!(decode(&big), Err(PmpError::TooLong(n)) if n == over));
        // A body one byte over the longest response is refused the same way.
        let mut just_over = encode_map_response(Protocol::Udp, ResultCode::Success, 0, 1, 0, 0);
        just_over.push(0);
        assert!(matches!(decode(&just_over), Err(PmpError::TooLong(17))));
    }

    #[test]
    fn another_version_is_refused() {
        // Version 2 is PCP (RFC 6887), which this client does not speak.
        let mut raw = encode_map_response(Protocol::Udp, ResultCode::Success, 0, 1, 0, 0);
        raw[0] = 2;
        assert!(matches!(decode(&raw), Err(PmpError::UnsupportedVersion(2))));
    }

    #[test]
    fn a_request_is_not_a_response() {
        // RFC 6886 §3: an opcode below 128 is a client request, so a gateway
        // sending one back to us is not answering anything.
        assert!(matches!(decode(&[0, 0]), Err(PmpError::IsRequest(0))));
        assert!(matches!(
            decode(&[0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(PmpError::IsRequest(2))
        ));
    }

    #[test]
    fn an_unknown_response_opcode_is_reported_not_fatal() {
        // A future gateway may add an operation; its answer is recorded and
        // treated as a failure rather than crashing the parser.
        let mut raw = vec![0, 200];
        raw.extend_from_slice(&0u16.to_be_bytes());
        raw.extend_from_slice(&[0; 12]);
        match decode(&raw).unwrap() {
            Response::Unexpected { opcode, result } => {
                assert_eq!(opcode, 200);
                assert_eq!(result, ResultCode::Success);
            }
            other => panic!("expected an unexpected-opcode response, got {other:?}"),
        }
    }

    #[test]
    fn a_definitive_error_ends_the_attempt_sequence() {
        // RFC 6886 §3.8: a gateway with NAT disabled answers rather than
        // staying silent, so an error answer should stop the retries.
        assert!(is_definitive_failure(ResultCode::NotAuthorized));
        assert!(is_definitive_failure(ResultCode::NetworkFailure));
        assert!(!is_definitive_failure(ResultCode::Success));
    }

    #[test]
    fn an_epoch_that_restarts_is_detected() {
        // RFC 6886 §3.6: the gateway reset its mapping state, so every lease
        // has to be recreated immediately.
        let now = std::time::Instant::now();
        let previous = Some((1000u32, now));
        // A later reading well below 1000 is a reset.
        assert!(epoch_went_backwards(previous, 5, now + std::time::Duration::from_secs(1)));
        // A reading consistent with elapsed time is not.
        assert!(!epoch_went_backwards(previous, 1000, now + std::time::Duration::from_secs(1)));
        assert!(!epoch_went_backwards(
            previous,
            1001,
            now + std::time::Duration::from_secs(1)
        ));
    }

    #[test]
    fn the_first_epoch_reading_is_not_a_reset() {
        // Nothing to compare against yet, so a low value is not a reset.
        let now = std::time::Instant::now();
        assert!(!epoch_went_backwards(None, 0, now));
    }

    #[test]
    fn a_small_backwards_jitter_is_not_a_reset() {
        // RFC 6886 §3.6 allows 2 seconds of slack before concluding a reboot,
        // so ordinary jitter must not trigger a needless re-map storm.
        let now = std::time::Instant::now();
        let previous = Some((1000u32, now));
        assert!(
            !epoch_went_backwards(previous, 999, now + std::time::Duration::from_secs(1)),
            "one second of jitter is not a reset"
        );
    }

    #[test]
    fn a_reset_after_a_long_gap_is_detected() {
        // The estimate advances by 7/8 of elapsed time, so a long gap widens
        // the window a reset must fall below.
        let now = std::time::Instant::now();
        let previous = Some((100u32, now));
        assert!(epoch_went_backwards(
            previous,
            10,
            now + std::time::Duration::from_secs(600)
        ));
    }

    #[test]
    fn the_constants_match_rfc6886() {
        assert_eq!(GATEWAY_PORT, 5351);
        assert_eq!(ANNOUNCE_PORT, 5350);
        assert_eq!(ANNOUNCE_GROUP.to_string(), "224.0.0.1");
        assert_eq!(RECOMMENDED_LIFETIME, 7200, "two hours");
        assert_eq!(MAX_ATTEMPTS, 9);
    }
}