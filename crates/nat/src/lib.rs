//! NAT traversal: asking the gateway for an inbound port mapping (FR-23).
//!
//! A client behind NAT cannot receive inbound peer connections unless the
//! gateway is told to forward the peer's listening port. Two protocols do that,
//! and this crate speaks both:
//!
//! - [`pmp`] — NAT-PMP (RFC 6886). One two-packet UDP exchange, and the reply
//!   carries the gateway's external address in the same message.
//! - [`igd`] — UPnP Internet Gateway Device v1. SSDP discovery, then a SOAP
//!   control call over TCP.
//!
//! NAT-PMP is tried first because it is far cheaper and, uniquely, tells the
//! client when the gateway has lost its mapping state, which RFC 6886 §3.6 and
//! §3.7 turn into automatic recovery. IGD is the fallback for the many
//! gateways that do not speak NAT-PMP at all.
//!
//! RFC 6886 §9 is worth reading before changing anything here: it explains why
//! the two protocols differ the way they do, and in particular why an IGD that
//! reports success may still not be the gateway the client's traffic actually
//! flows through.
#![forbid(unsafe_code)]

pub mod igd;
pub mod pmp;

pub use pmp::{Protocol, ResultCode};

use std::net::SocketAddr;
use std::time::Duration;

/// The mapping this client asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapping {
    /// The port the client listens on for inbound peers.
    pub internal_port: u16,
    /// The port on the gateway. Zero until a mapping is granted, because the
    /// gateway may assign a port other than the one asked for.
    pub external_port: u16,
    pub protocol: Protocol,
}

impl Mapping {
    /// A mapping that asks for the same port outside as inside, which is what a
    /// peer port wants so the announced port matches what peers dial.
    pub fn new(internal_port: u16, protocol: Protocol) -> Self {
        Self {
            internal_port,
            external_port: internal_port,
            protocol,
        }
    }
}

/// The outcome of one mapping attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The gateway granted a mapping. `external` is the port peers should dial.
    Mapped {
        external: SocketAddr,
        external_port: u16,
    },
    /// The gateway answered, and refused.
    Refused(ResultCode),
    /// The gateway did not answer within the retry schedule. This is the normal
    /// result on a network with no NAT-PMP gateway, and is not an error worth
    /// repeating loudly (RFC 6886 §3.8).
    NoResponse,
    /// The gateway does not implement this protocol at all.
    Unsupported,
}

impl Outcome {
    /// Whether a mapping now exists.
    pub fn is_mapped(&self) -> bool {
        matches!(self, Outcome::Mapped { .. })
    }

    /// A short description for the log and the status bar (§5.4).
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Mapped { .. } => "mapped",
            Outcome::Refused(_) => "refused",
            Outcome::NoResponse => "no response",
            Outcome::Unsupported => "unsupported",
        }
    }
}

/// The retry schedule RFC 6886 §3.1 describes: wait 250 ms, retransmit, and
/// double the interval each time, giving up after the ninth attempt.
///
/// The engine is synchronous, so the waits happen across ticks rather than in a
/// blocking loop. This table is what the driver consults to know how long to
/// leave a request outstanding.
pub fn retry_intervals() -> Vec<Duration> {
    let mut out = Vec::with_capacity(pmp::MAX_ATTEMPTS as usize);
    let mut interval = pmp::FIRST_RETRY;
    for _ in 0..pmp::MAX_ATTEMPTS {
        out.push(interval);
        interval *= 2;
    }
    out
}

/// Half the granted lifetime, which is when RFC 6886 §3.3 says a renewal should
/// be sent.
///
/// The result is clamped so a gateway that grants an implausibly short lifetime
/// cannot make the client renew in a tight loop.
pub fn renewal_delay(lifetime: Duration) -> Duration {
    let half = lifetime / 2;
    // A minute is the floor: renewing faster than this would hammer the gateway
    // for no benefit, since the mapping would not have expired.
    const FLOOR: Duration = Duration::from_secs(60);
    // A day is the ceiling, so a gateway granting an enormous lifetime still
    // gets re-checked periodically.
    const CEILING: Duration = Duration::from_secs(24 * 60 * 60);
    half.clamp(FLOOR, CEILING)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mapping_asks_for_the_same_port_outside() {
        let m = Mapping::new(6881, Protocol::Tcp);
        assert_eq!(m.external_port, m.internal_port);
        assert_eq!(m.protocol, Protocol::Tcp);
    }

    #[test]
    fn the_retry_schedule_doubles_from_250ms() {
        // RFC 6886 §3.1: 250 ms, then 500 ms, then 1 s, and so on.
        let waits = retry_intervals();
        assert_eq!(waits.len(), pmp::MAX_ATTEMPTS as usize, "nine attempts");
        assert_eq!(waits[0], Duration::from_millis(250));
        assert_eq!(waits[1], Duration::from_millis(500));
        assert_eq!(waits[2], Duration::from_secs(1));
        assert_eq!(waits[3], Duration::from_secs(2));
        // Each is exactly double the last.
        for w in waits.windows(2) {
            assert_eq!(w[1], w[0] * 2, "the interval doubles");
        }
    }

    #[test]
    fn a_two_hour_lease_is_renewed_after_one() {
        // RFC 6886 §3.3 recommends renewing at half the lifetime, like DHCP.
        let delay = renewal_delay(Duration::from_secs(pmp::RECOMMENDED_LIFETIME.into()));
        assert_eq!(delay, Duration::from_secs(3600), "half of two hours");
    }

    #[test]
    fn a_short_lease_does_not_cause_a_renewal_storm() {
        // A gateway granting a one-second lifetime would otherwise make the
        // client re-map every half second, which no useful mapping needs.
        let delay = renewal_delay(Duration::from_secs(1));
        assert_eq!(delay, Duration::from_secs(60), "clamped to a floor");
        let delay = renewal_delay(Duration::ZERO);
        assert_eq!(delay, Duration::from_secs(60), "a zero lifetime too");
    }

    #[test]
    fn an_enormous_lease_is_still_rechecked() {
        let delay = renewal_delay(Duration::from_secs(u32::MAX.into()));
        assert_eq!(delay, Duration::from_secs(24 * 60 * 60), "clamped to a day");
    }

    #[test]
    fn an_outcome_reports_whether_a_mapping_exists() {
        assert!(Outcome::Mapped {
            external: "203.0.113.1:6881".parse().unwrap(),
            external_port: 6881
        }
        .is_mapped());
        assert!(!Outcome::Refused(ResultCode::NotAuthorized).is_mapped());
        assert!(!Outcome::NoResponse.is_mapped());
        assert!(!Outcome::Unsupported.is_mapped());
    }

    #[test]
    fn an_outcome_has_a_short_description() {
        // §5.4: the status bar and support bundle need a short label.
        for (o, text) in [
            (Outcome::NoResponse, "no response"),
            (Outcome::Unsupported, "unsupported"),
            (Outcome::Refused(ResultCode::OutOfResources), "refused"),
        ] {
            assert_eq!(o.as_str(), text);
        }
    }
}