use base64::{engine::general_purpose::STANDARD, Engine};
use smoltcp::wire::Ipv4Cidr;
use std::net::{Ipv4Addr, SocketAddr};

pub(crate) struct Config {
    pub key: [u8; 32],
    pub peer: [u8; 32],
    pub psk: Option<[u8; 32]>,
    pub address: Ipv4Cidr,
    pub dns: Ipv4Addr,
    pub endpoint: SocketAddr,
    pub allowed: Vec<Ipv4Cidr>,
    pub gateway: Option<Ipv4Addr>,
    pub keepalive: Option<u16>,
}
pub(crate) fn parse(
    text: &str,
    resolve_endpoint: impl FnOnce(&str, u16) -> Result<SocketAddr, String>,
) -> Result<Config, String> {
    let mut section = "";
    let (mut key, mut peer, mut psk) = (None, None, None);
    let (mut address, mut dns, mut endpoint, mut keepalive) = (None, None, None, None);
    let mut allowed = Vec::new();
    let decode = |v: &str| {
        STANDARD
            .decode(v)
            .ok()
            .and_then(|k| k.try_into().ok())
            .ok_or("invalid WireGuard key")
    };
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            section = line;
            continue;
        }
        let (k, v) = line.split_once('=').ok_or("invalid WireGuard setting")?;
        let v = v.trim();
        match (section, k.trim()) {
            ("[Interface]", "PrivateKey") => key = Some(decode(v)?),
            ("[Interface]", "Address") => {
                address = v.split(',').find_map(|ip| ip.trim().parse().ok())
            }
            ("[Interface]", "DNS") => dns = v.split(',').find_map(|ip| ip.trim().parse().ok()),
            ("[Peer]", "PublicKey") => {
                if peer.is_some() {
                    return Err("one WireGuard peer is supported".into());
                }
                peer = Some(decode(v)?);
            }
            ("[Peer]", "PresharedKey") => psk = Some(decode(v)?),
            ("[Peer]", "Endpoint") => endpoint = Some(v),
            ("[Peer]", "AllowedIPs") => {
                for ip in v.split(',').map(str::trim) {
                    if ip.parse::<std::net::Ipv6Addr>().is_ok() || ip.contains(':') {
                        continue;
                    }
                    allowed.push(ip.parse().map_err(|_| "invalid IPv4 AllowedIPs entry")?);
                }
            }
            ("[Peer]", "PersistentKeepalive") => {
                keepalive = Some(v.parse().map_err(|_| "invalid keepalive")?)
            }
            _ => {}
        }
    }
    if allowed.is_empty() {
        return Err("no IPv4 AllowedIPs".into());
    }
    Ok(Config {
        key: key.ok_or("missing private key")?,
        peer: peer.ok_or("missing peer key")?,
        psk,
        address: address.ok_or("missing IPv4 address")?,
        dns: dns.ok_or("missing IPv4 DNS server")?,
        gateway: None,
        endpoint: {
            let endpoint = endpoint.ok_or("missing WireGuard endpoint")?;
            let (host, port) = endpoint
                .rsplit_once(':')
                .ok_or("expected WireGuard endpoint host:port")?;
            let port = port
                .parse::<u16>()
                .ok()
                .filter(|&p| p != 0)
                .ok_or("invalid WireGuard endpoint port")?;
            let host = if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                ip.parse::<std::net::Ipv6Addr>()
                    .map_err(|_| "invalid IPv6 endpoint")?;
                ip
            } else {
                if host.is_empty()
                    || host.contains([':', '[', ']'])
                    || host.chars().any(char::is_whitespace)
                {
                    return Err("invalid WireGuard endpoint host".into());
                }
                host
            };
            resolve_endpoint(host, port)?
        },
        allowed,
        keepalive,
    })
}
