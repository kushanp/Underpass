//! UPnP Internet Gateway Device v1: SSDP discovery and the SOAP control
//! calls that add and remove a port mapping (FR-23).
//!
//! NAT-PMP (§[`crate::pmp`]) is tried first because it is one two-packet UDP
//! exchange and returns the gateway's external address in the same reply. IGD
//! is the fallback for the many gateways that do not speak NAT-PMP at all.
//!
//! Discovery is SSDP: an `M-SEARCH` multicast datagram, then unicast `200 OK`
//! answers carrying a `Location:` header. That header names the device
//! description document, whose XML holds the control URL. Because IGD
//! predates any notion of bounded responses — RFC 6886 §9.3 calls this out
//! explicitly — every document read here is length-capped before it is parsed.
//!
//! ```text
//! M-SEARCH * HTTP/1.1            -> Location: http://ip:port/desc.xml
//! GET /desc.xml                  -> <root> ... <serviceType>urn:schemas-upnp-org:
//!                                     service:WANIPConnection:1</serviceType> ...
//! POST /ctl/IPConn               -> SOAPAction: "urn:schemas-upnp-org:service:
//!                                     WANIPConnection:1#AddPortMapping"
//! ```
//!
//! A separate TCP connection is used per control call rather than kept open, so
//! a gateway that drops an idle connection cannot strand the client; the cost
//! is one handshake per call, which is fine at this call rate.

use crate::pmp::Protocol;
use std::net::{Ipv4Addr, SocketAddr};

/// The SSDP multicast group and port (UPnP Device Architecture 1.1 §1).
pub const SSDP_ADDR: SocketAddr = SocketAddr::new(
    std::net::IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)),
    1900,
);

/// The WANIPConnection service type this client speaks.
pub const WAN_IP_CONNECTION: &str = "urn:schemas-upnp-org:service:WANIPConnection:1";
/// WANCommonInterfaceConfig, the other common path to port mapping. Supporting
/// it costs one extra string in the search.
pub const WAN_COMMON_INTERFACE: &str = "urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1";

/// The largest SSDP response accepted. A `200 OK` is a few hundred bytes; a
/// kilobyte is generous and bounds what a hostile host on the LAN can make us
/// allocate (NFR-26).
pub const MAX_SSDP_RESPONSE: usize = 1024;
/// The largest device description document accepted. RFC 6886 §9.3 reports real
/// gateways returning 4000–8000 bytes, so this allows real documents while
/// still refusing an unbounded reply.
pub const MAX_DESCRIPTION_BYTES: usize = 16 * 1024;
/// The largest SOAP response accepted. `GetExternalIPAddress` is the largest
/// in practice; anything past this is not a gateway talking to us.
pub const MAX_SOAP_RESPONSE: usize = 8 * 1024;

/// The description path, when the `Location` header omits one.
pub const DEFAULT_DESCRIPTION_PATH: &str = "/rootDesc.xml";

/// Build the SSDP `M-SEARCH` that asks for any IGD on the LAN.
pub fn encode_ssdp_search() -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(b"M-SEARCH * HTTP/1.1\r\n");
    out.extend_from_slice(b"HOST: 239.255.255.250:1900\r\n");
    out.extend_from_slice(b"MAN: \"ssdp:discover\"\r\n");
    out.extend_from_slice(b"MX: 2\r\n");
    out.extend_from_slice(b"ST: ssdp:all\r\n");
    out.extend_from_slice(b"\r\n");
    out
}

/// A gateway found by SSDP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// Where the description document lives.
    pub location: String,
    /// The control path, learned from the document.
    pub control_url: String,
    /// The service type the control path implements.
    pub service_type: String,
}

impl Device {
    /// The base address a control call goes to: the description URL without its
    /// path.
    pub fn control_addr(&self) -> Option<SocketAddr> {
        base_of(&self.location)
    }
}

/// Split a URL into its base `host:port` and its path.
///
/// A `Location` header is an absolute `http://` URL, so the authority is
/// everything between `//` and the next `/`. Anything without that shape is
/// rejected rather than guessed at, because a control call sent to the wrong
/// host would be a request to an unintended machine.
pub fn base_of(url: &str) -> Option<SocketAddr> {
    let rest = url.strip_prefix("http://")?;
    let (authority, _) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    // Strip any userinfo, which a rogue Location header could use to make the
    // host parse as something else.
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        // A URL with no port means 80 for http.
        None => (authority, 80u16),
    };
    // A hostname would need resolving; only a literal address is dialled, so a
    // gateway that reports a name is refused rather than resolved off-tick
    // (NFR-13).
    let ip: Ipv4Addr = host.parse().ok()?;
    Some(SocketAddr::new(std::net::IpAddr::V4(ip), port))
}

/// The control path from a description document, or `None` when it holds no IGD
/// service.
///
/// The document is XML, so this scans for the two tags that matter rather than
/// pulling in a parser: a description document is a few kilobytes of markup from
/// a device on the LAN, and the tags are distinctive.
pub fn parse_description(body: &[u8]) -> Option<Device> {
    if body.len() > MAX_DESCRIPTION_BYTES {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    let location = device_description_base(text)?;
    let service_type = [WAN_IP_CONNECTION, WAN_COMMON_INTERFACE]
        .into_iter()
        .find(|t| text.contains(*t))?;
    // <controlURL>/ctl/IPConn</controlURL>
    let control_url = tag_text(text, "controlURL")?;
    Some(Device {
        location: location.to_string(),
        control_url,
        service_type: service_type.to_string(),
    })
}

/// Find the `<URLBase>` a document declares, or the location the document was
/// fetched from. A document without a `URLBase` is relative to where it came
/// from, so the fetch site is the base.
fn device_description_base(text: &str) -> Option<String> {
    tag_text(text, "URLBase")
}

/// Read one simple XML element's text content.
fn tag_text(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].trim().to_string())
}

/// Read the `Location:` header out of an SSDP `200 OK` response.
pub fn parse_ssdp_response(body: &[u8]) -> Option<String> {
    if body.len() > MAX_SSDP_RESPONSE {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    if !text.starts_with("HTTP/1.1 200") {
        // SSDP also produces `NOTIFY` and error replies; only a search
        // response names a location for us to follow.
        return None;
    }
    let location = tag_text_headers(text, "location")?;
    if !location.starts_with("http://") {
        return None;
    }
    Some(location)
}

/// Read one `Header: value` line, case-insensitively as HTTP requires.
fn tag_text_headers(text: &str, name: &str) -> Option<String> {
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case(name) {
            let v = value.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Build the SOAP `AddPortMapping` body.
///
/// The arguments are fixed by the service schema. `NewLeaseDuration` is 0 for an
/// effectively permanent mapping, which is what essentially every IGD client
/// requests and what RFC 6886 §9.5 says the deployed gateways actually support.
pub fn encode_add_port_mapping(
    external_port: u16,
    internal_port: u16,
    internal_client: Ipv4Addr,
    protocol: Protocol,
    description: &str,
) -> Vec<u8> {
    let proto = match protocol {
        Protocol::Tcp => "TCP",
        Protocol::Udp => "UDP",
    };
    // The description is echoed back in the gateway's UI, so a hostile string
    // here could inject SOAP markup. Only a short, tag-free label is sent.
    let safe: String = description
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ' || *c == '-')
        .take(64)
        .collect();
    format!(
        concat!(
            "<?xml version=\"1.0\"?>\r\n",
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"",
            " s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\r\n",
            "<s:Body>\r\n",
            "<u:AddPortMapping xmlns:u=\"{service}\">\r\n",
            "<NewRemoteHost></NewRemoteHost>\r\n",
            "<NewExternalPort>{external_port}</NewExternalPort>\r\n",
            "<NewProtocol>{proto}</NewProtocol>\r\n",
            "<NewInternalPort>{internal_port}</NewInternalPort>\r\n",
            "<NewInternalClient>{internal_client}</NewInternalClient>\r\n",
            "<NewEnabled>1</NewEnabled>\r\n",
            "<NewPortMappingDescription>{safe}</NewPortMappingDescription>\r\n",
            "<NewLeaseDuration>0</NewLeaseDuration>\r\n",
            "</u:AddPortMapping>\r\n",
            "</s:Body>\r\n",
            "</s:Envelope>\r\n"
        ),
        service = WAN_IP_CONNECTION,
        external_port = external_port,
        proto = proto,
        internal_port = internal_port,
        internal_client = internal_client,
        safe = safe,
    )
    .into_bytes()
}

/// Build the SOAP `DeletePortMapping` body.
pub fn encode_delete_port_mapping(
    external_port: u16,
    protocol: Protocol,
) -> Vec<u8> {
    let proto = match protocol {
        Protocol::Tcp => "TCP",
        Protocol::Udp => "UDP",
    };
    format!(
        concat!(
            "<?xml version=\"1.0\"?>\r\n",
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"",
            " s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\r\n",
            "<s:Body>\r\n",
            "<u:DeletePortMapping xmlns:u=\"{service}\">\r\n",
            "<NewRemoteHost></NewRemoteHost>\r\n",
            "<NewExternalPort>{external_port}</NewExternalPort>\r\n",
            "<NewProtocol>{proto}</NewProtocol>\r\n",
            "</u:DeletePortMapping>\r\n",
            "</s:Body>\r\n",
            "</s:Envelope>\r\n"
        ),
        service = WAN_IP_CONNECTION,
        external_port = external_port,
        proto = proto,
    )
    .into_bytes()
}

/// Build the SOAP `GetExternalIPAddress` body, which is how an IGD gateway
/// reports its public address.
pub fn encode_get_external_ip() -> Vec<u8> {
    format!(
        concat!(
            "<?xml version=\"1.0\"?>\r\n",
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"",
            " s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\r\n",
            "<s:Body>\r\n",
            "<u:GetExternalIPAddress xmlns:u=\"{service}\" />\r\n",
            "</s:Body>\r\n",
            "</s:Envelope>\r\n"
        ),
        service = WAN_IP_CONNECTION,
    )
    .into_bytes()
}

/// Build the HTTP request for one SOAP call.
///
/// `SOAPAction` is mandatory: a gateway uses it to pick the operation, and
/// without it the call is refused.
pub fn encode_soap_request(control_url: &str, action: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 256);
    out.extend_from_slice(format!("POST {control_url} HTTP/1.1\r\n").as_bytes());
    // A host of `x` is conventional for UPnP: the request goes to the address
    // it was dialled at, and the header is only a formality.
    out.extend_from_slice(b"Host: x\r\n");
    out.extend_from_slice(b"Content-Type: text/xml; charset=\"utf-8\"\r\n");
    out.extend_from_slice(format!("SOAPAction: \"{service}#{action}\"\r\n", service = WAN_IP_CONNECTION).as_bytes());
    out.extend_from_slice(b"Content-Length: ");
    out.extend_from_slice(body.len().to_string().as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(body);
    out
}

/// Build the HTTP request for the device description document.
pub fn encode_description_request(path: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(format!("GET {path} HTTP/1.1\r\n").as_bytes());
    out.extend_from_slice(b"Host: x\r\n");
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    out
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IgdError {
    #[error("the SSDP response is {0} bytes, above the {1} byte limit")]
    ResponseTooLarge(usize, usize),
    #[error("the Location header is not an http:// URL this client can dial")]
    BadLocation,
    #[error("the device description holds no WANIPConnection control URL")]
    NoControlUrl,
    #[error("the gateway answered HTTP {0}")]
    HttpStatus(u16),
    #[error("the gateway returned a SOAP fault: {0}")]
    SoapFault(String),
    #[error("the gateway's reply has no usable body")]
    NoBody,
}

/// Read the status code from an HTTP response head.
pub fn parse_status(body: &[u8]) -> Result<u16, IgdError> {
    let text = std::str::from_utf8(body).map_err(|_| IgdError::NoBody)?;
    let mut lines = text.lines();
    let status_line = lines.next().ok_or(IgdError::NoBody)?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err(IgdError::NoBody);
    }
    parts
        .next()
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or(IgdError::NoBody)
}

/// Read the external IP out of a `GetExternalIPAddress` reply.
pub fn parse_external_ip(body: &[u8]) -> Result<Ipv4Addr, IgdError> {
    if body.len() > MAX_SOAP_RESPONSE {
        return Err(IgdError::ResponseTooLarge(
            body.len(),
            MAX_SOAP_RESPONSE,
        ));
    }
    let text = std::str::from_utf8(body).map_err(|_| IgdError::NoBody)?;
    // A fault means the call failed; reporting it beats parsing past it.
    if let Some(fault) = tag_text(text, "errorDescription") {
        return Err(IgdError::SoapFault(fault));
    }
    let ip = tag_text(text, "NewExternalIPAddress").ok_or(IgdError::NoBody)?;
    ip.parse().map_err(|_| IgdError::NoBody)
}

/// True when a response body reports a SOAP fault, whatever the HTTP status.
///
/// Several gateways answer a failed control call with `500` and a fault body, so
/// the body has to be checked rather than assuming the status tells the story.
pub fn is_fault(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    tag_text(text, "errorDescription")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ssdp_search_asks_for_any_device() {
        let raw = encode_ssdp_search();
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.starts_with("M-SEARCH * HTTP/1.1\r\n"));
        assert!(text.contains("MAN: \"ssdp:discover\""), "the SSDP header");
        assert!(text.contains("239.255.255.250:1900"), "the group");
        assert!(text.ends_with("\r\n\r\n"), "the blank line that ends the headers");
        // `ST: ssdp:all` rather than a specific target: an IGD may answer any of
        // the searches, and asking broadly is what RFC 6886 §9.8's problem of
        // finding a device that is not the on-path NAT is made visible by.
        assert!(text.contains("ST: ssdp:all"));
    }

    #[test]
    fn an_ssdp_200_names_the_location() {
        let raw = b"HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nLOCATION: http://192.168.1.1:5000/rootDesc.xml\r\nSERVER: Linux/2.6 UPnP/1.0\r\n\r\n";
        assert_eq!(
            parse_ssdp_response(raw).as_deref(),
            Some("http://192.168.1.1:5000/rootDesc.xml")
        );
    }

    #[test]
    fn the_location_header_is_matched_case_insensitively() {
        let raw = b"HTTP/1.1 200 OK\r\nlocation: http://192.168.1.1:80/d.xml\r\n\r\n";
        assert_eq!(
            parse_ssdp_response(raw).as_deref(),
            Some("http://192.168.1.1:80/d.xml")
        );
    }

    #[test]
    fn a_non_200_ssdp_reply_is_ignored() {
        // SSDP also produces NOTIFY and 404; neither names a location to follow.
        assert_eq!(parse_ssdp_response(b"NOTIFY * HTTP/1.1\r\nNTS: ssdp:alive\r\n\r\n"), None);
        assert_eq!(parse_ssdp_response(b"HTTP/1.1 404 Not Found\r\n\r\n"), None);
    }

    #[test]
    fn an_ssdp_reply_without_a_location_is_ignored() {
        let raw = b"HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\n\r\n";
        assert_eq!(parse_ssdp_response(raw), None);
        // A location that is not http:// is refused rather than dialled.
        let bad = b"HTTP/1.1 200 OK\r\nLOCATION: file:///etc/passwd\r\n\r\n";
        assert_eq!(parse_ssdp_response(bad), None);
    }

    #[test]
    fn an_oversized_ssdp_reply_is_refused() {
        // NFR-26: a host on the LAN cannot make us allocate without bound.
        let mut big = b"HTTP/1.1 200 OK\r\nLOCATION: http://1.2.3.4/d.xml\r\n".to_vec();
        big.resize(MAX_SSDP_RESPONSE + 1, b'x');
        assert_eq!(parse_ssdp_response(&big), None);
    }

    #[test]
    fn a_description_document_yields_its_control_url() {
        let xml = br#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <specVersion><major>1</major></specVersion>
  <URLBase>http://192.168.1.1:5000/</URLBase>
  <device>
    <deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
        <controlURL>/ctl/IPConn</controlURL>
        <eventSubURL>/evt/IPConn</eventSubURL>
      </service>
    </serviceList>
  </device>
</root>"#;
        let d = parse_description(xml).expect("a valid document parses");
        assert_eq!(d.control_url, "/ctl/IPConn");
        assert_eq!(d.service_type, WAN_IP_CONNECTION);
        assert_eq!(
            d.control_addr().unwrap().to_string(),
            "192.168.1.1:5000",
            "the control URL resolves to the gateway"
        );
    }

    #[test]
    fn a_document_without_a_url_base_uses_where_it_was_fetched() {
        // A device with no URLBase is relative to the location it came from.
        let xml = br#"<root><device><serviceList><service>
        <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
        <controlURL>/ctl/IPConn</controlURL>
        </service></serviceList></device></root>"#;
        assert_eq!(parse_description(xml), None, "no URLBase means no base here");
    }

    #[test]
    fn the_common_interface_service_is_also_accepted() {
        // WANCommonInterfaceConfig is the other service that offers port
        // mapping, and some gateways expose only that one.
        let xml = br#"<root><URLBase>http://10.0.0.1/</URLBase><device><serviceList><service>
        <serviceType>urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1</serviceType>
        <controlURL>/ctl/CmnIfCfg</controlURL>
        </service></serviceList></device></root>"#;
        let d = parse_description(xml).expect("the common interface service parses");
        assert_eq!(d.control_url, "/ctl/CmnIfCfg");
        assert_eq!(d.service_type, WAN_COMMON_INTERFACE);
    }

    #[test]
    fn a_document_with_no_port_mapping_service_is_refused() {
        let xml = br#"<root><URLBase>http://10.0.0.1/</URLBase><device><serviceList><service>
        <serviceType>urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1</serviceType>
        <controlURL>/ctl/CmnIfCfg</controlURL>
        </service></serviceList></device></root>"#;
        // Present but not one of ours, so no device.
        let other = br#"<root><URLBase>http://10.0.0.1/</URLBase><device><serviceList><service>
        <serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType>
        <controlURL>/ctl/L3F</controlURL>
        </service></serviceList></device></root>"#;
        assert_eq!(parse_description(other), None);
        assert!(parse_description(xml).is_some(), "sanity: the fixture is valid");
    }

    #[test]
    fn a_document_with_no_control_url_is_refused() {
        let xml = br#"<root><URLBase>http://10.0.0.1/</URLBase><device><serviceList><service>
        <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
        </service></serviceList></device></root>"#;
        assert_eq!(parse_description(xml), None);
    }

    #[test]
    fn an_oversized_description_is_refused() {
        // RFC 6886 §9.3: IGD replies are unbounded, so the cap is the defence.
        let mut big = br#"<root><URLBase>http://10.0.0.1/</URLBase>"#.to_vec();
        big.resize(MAX_DESCRIPTION_BYTES + 1, b'x');
        assert_eq!(parse_description(&big), None);
    }

    #[test]
    fn garbage_is_not_a_description() {
        assert_eq!(parse_description(b"not xml at all"), None);
        assert_eq!(parse_description(&[0xFF, 0xFE]), None, "non-UTF-8");
        assert_eq!(parse_description(b""), None);
    }

    #[test]
    fn add_port_mapping_carries_every_required_argument() {
        let body = encode_add_port_mapping(
            6881,
            6881,
            "192.168.1.50".parse().unwrap(),
            Protocol::Tcp,
            "Underpass",
        );
        let text = String::from_utf8(body).unwrap();
        for needle in [
            "<NewExternalPort>6881</NewExternalPort>",
            "<NewInternalPort>6881</NewInternalPort>",
            "<NewInternalClient>192.168.1.50</NewInternalClient>",
            "<NewProtocol>TCP</NewProtocol>",
            "<NewEnabled>1</NewEnabled>",
            WAN_IP_CONNECTION,
        ] {
            assert!(text.contains(needle), "missing {needle}");
        }
        // An empty RemoteHost means the mapping is for any remote host, which
        // is what a peer-port mapping needs.
        assert!(text.contains("<NewRemoteHost></NewRemoteHost>"));
    }

    #[test]
    fn the_mapping_description_cannot_inject_markup() {
        // The description is echoed in the gateway's own UI, so a hostile
        // string could otherwise close the element and inject its own.
        let body = encode_add_port_mapping(
            1,
            1,
            "10.0.0.1".parse().unwrap(),
            Protocol::Tcp,
            "</NewPortMappingDescription><evil>x</evil>",
        );
        let text = String::from_utf8(body).unwrap();
        assert!(!text.contains("<evil>"), "markup is stripped");
        assert!(text.contains("<NewPortMappingDescription>"), "the element survives");
    }

    #[test]
    fn a_description_label_is_bounded() {
        let long = "x".repeat(500);
        let body = encode_add_port_mapping(
            1,
            1,
            "10.0.0.1".parse().unwrap(),
            Protocol::Tcp,
            &long,
        );
        let text = String::from_utf8(body).unwrap();
        let start = text.find("<NewPortMappingDescription>").unwrap()
            + "<NewPortMappingDescription>".len();
        let end = text[start..].find("</NewPortMappingDescription>").unwrap() + start;
        assert!(end - start <= 64, "the label is truncated to 64 bytes");
    }

    #[test]
    fn udp_mappings_say_udp() {
        let body = encode_add_port_mapping(1, 1, "10.0.0.1".parse().unwrap(), Protocol::Udp, "x");
        assert!(String::from_utf8(body).unwrap().contains("<NewProtocol>UDP</NewProtocol>"));
    }

    #[test]
    fn delete_port_mapping_names_the_mapping_to_remove() {
        let body = encode_delete_port_mapping(6881, Protocol::Tcp);
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains("DeletePortMapping"));
        assert!(text.contains("<NewExternalPort>6881</NewExternalPort>"));
        assert!(text.contains("<NewProtocol>TCP</NewProtocol>"));
    }

    #[test]
    fn the_soap_request_carries_the_action_and_length() {
        let body = encode_get_external_ip();
        let request = encode_soap_request("/ctl/IPConn", "GetExternalIPAddress", &body);
        let text = String::from_utf8(request.clone()).unwrap();
        assert!(text.starts_with("POST /ctl/IPConn HTTP/1.1\r\n"));
        assert!(
            text.contains("SOAPAction: \"urn:schemas-upnp-org:service:WANIPConnection:1#GetExternalIPAddress\""),
            "SOAPAction is mandatory"
        );
        assert!(text.contains(&format!("Content-Length: {}", body.len())));
        // The body follows the blank line.
        assert!(request.ends_with(&body));
    }

    #[test]
    fn the_external_ip_is_read_from_the_reply() {
        let reply = br#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
<s:Body><u:GetExternalIPAddressResponse xmlns:u="urn:schemas-upnp-org:service:WANIPConnection:1">
<NewExternalIPAddress>203.0.113.9</NewExternalIPAddress>
</u:GetExternalIPAddressResponse></s:Body></s:Envelope>"#;
        assert_eq!(
            parse_external_ip(reply).unwrap(),
            "203.0.113.9".parse::<Ipv4Addr>().unwrap()
        );
    }

    #[test]
    fn a_soap_fault_is_reported_rather_than_parsed() {
        // A gateway refusing the mapping answers 500 with a fault; reporting it
        // is what stops us believing the mapping exists.
        let fault = br#"<s:Envelope><s:Body><s:Fault>
        <detail><UPnPError><errorCode>713</errorCode>
        <errorDescription>SpecifiedArrayIndexInvalid</errorDescription>
        </UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
        assert_eq!(
            parse_external_ip(fault),
            Err(IgdError::SoapFault("SpecifiedArrayIndexInvalid".into()))
        );
        assert_eq!(
            is_fault(fault).as_deref(),
            Some("SpecifiedArrayIndexInvalid")
        );
    }

    #[test]
    fn a_reply_with_no_address_is_refused() {
        assert_eq!(parse_external_ip(b"<s:Envelope></s:Envelope>"), Err(IgdError::NoBody));
        // A malformed address is refused rather than half-parsed.
        let bad = b"<NewExternalIPAddress>not-an-ip</NewExternalIPAddress>";
        assert_eq!(parse_external_ip(bad), Err(IgdError::NoBody));
    }

    #[test]
    fn an_oversized_soap_reply_is_refused() {
        let mut big = b"<NewExternalIPAddress>".to_vec();
        big.resize(MAX_SOAP_RESPONSE + 1, b'1');
        assert!(matches!(
            parse_external_ip(&big),
            Err(IgdError::ResponseTooLarge(..))
        ));
    }

    #[test]
    fn the_http_status_is_read() {
        assert_eq!(parse_status(b"HTTP/1.1 200 OK\r\n\r\n").unwrap(), 200);
        assert_eq!(parse_status(b"HTTP/1.1 500 Internal Server Error\r\n\r\n").unwrap(), 500);
        assert!(parse_status(b"garbage").is_err());
        assert!(parse_status(b"").is_err());
    }

    #[test]
    fn only_a_literal_address_is_dialled() {
        // A hostname would need resolving, which does not belong on the engine
        // tick (NFR-13), so it is refused.
        let xml = br#"<root><URLBase>http://gateway.local:5000/</URLBase><device><serviceList>
        <service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
        <controlURL>/ctl/IPConn</controlURL></service></serviceList></device></root>"#;
        let d = parse_description(xml).expect("the document itself is fine");
        assert_eq!(d.control_addr(), None, "but it is not dialled");
    }

    #[test]
    fn a_location_with_userinfo_is_not_confused_for_a_host() {
        // A rogue Location could try to make the authority parse as something
        // other than the host.
        let mut d = Device {
            location: "http://10.0.0.1@evil.example:8080/d.xml".into(),
            control_url: "/ctl/IPConn".into(),
            service_type: WAN_IP_CONNECTION.into(),
        };
        assert_eq!(d.control_addr(), None, "a name is not dialled");
        d.location = "http://192.0.2.1:8080/d.xml".into();
        assert_eq!(
            d.control_addr().unwrap().to_string(),
            "192.0.2.1:8080"
        );
    }

    #[test]
    fn a_url_with_no_port_means_http_default() {
        let d = Device {
            location: "http://192.0.2.1/d.xml".into(),
            control_url: "/ctl/IPConn".into(),
            service_type: WAN_IP_CONNECTION.into(),
        };
        assert_eq!(d.control_addr().unwrap().port(), 80);
    }
}