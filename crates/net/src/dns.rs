use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

/// Resolve IPv4 peers and trackers with a connected, stack-owned DNS socket.
pub fn resolve(
    mut socket: crate::PacketSocket,
    server: Ipv4Addr,
    host: &str,
    port: u16,
) -> io::Result<Vec<SocketAddr>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid DNS response");
    let name = host.trim_end_matches('.');
    if name.len() > 253
        || name
            .split('.')
            .any(|l| l.is_empty() || l.len() > 63 || !l.is_ascii())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid DNS name",
        ));
    }
    socket.connect((server, 53).into())?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    // The connected socket checks the server endpoint. Use a new ephemeral port and ID for each query.
    use std::hash::{BuildHasher, RandomState};
    let id = RandomState::new().hash_one(name) as u16;
    let mut query = vec![0; 12];
    query[..2].copy_from_slice(&id.to_be_bytes());
    query[2] = 1;
    query[5] = 1;
    for label in name.split('.') {
        query.push(label.len() as u8);
        query.extend(label.bytes());
    }
    query.extend_from_slice(&[0, 0, 1, 0, 1]);
    socket.send(&query)?;
    let mut buffer = [0; 4096];
    let n = socket.recv(&mut buffer)?;
    let buf = &buffer[..n];
    let word = |pos| -> io::Result<u16> {
        Ok(u16::from_be_bytes(
            buf.get(pos..pos + 2)
                .ok_or_else(invalid)?
                .try_into()
                .unwrap(),
        ))
    };
    if word(0)? != id
        || word(2)? & 0xfa0f != 0x8000
        || word(4)? != 1
        || buf.get(12..query.len()) != Some(&query[12..])
    {
        return Err(invalid());
    }
    let mut cursor = query.len();
    let mut result = Vec::new();
    for _ in 0..word(6)? {
        loop {
            let length = *buf.get(cursor).ok_or_else(invalid)?;
            cursor += 1;
            if length == 0 {
                break;
            }
            if length & 0xc0 == 0xc0 {
                cursor += 1;
                break;
            }
            if length > 63 {
                return Err(invalid());
            }
            cursor += usize::from(length);
        }
        let kind = word(cursor)?;
        let class = word(cursor + 2)?;
        let length = usize::from(word(cursor + 8)?);
        cursor += 10;
        let data = buf.get(cursor..cursor + length).ok_or_else(invalid)?;
        if kind == 1 && class == 1 && data.len() == 4 {
            result.push(SocketAddr::from((
                [data[0], data[1], data[2], data[3]],
                port,
            )));
        }
        cursor += length;
    }
    Ok(result)
}
