//! The protocol encryption handshake (MSE), run on the network thread before
//! the BEP 3 handshake.
//!
//! The exchange, with A the side that dialled:
//!
//! 1. A sends its Diffie-Hellman key and random padding.
//! 2. B sends its key and padding. Both now hold the shared secret `S`.
//! 3. A sends `HASH('req1', S)`, a hash that names the torrent to anyone who
//!    already has its info hash, and then, RC4-encrypted: the verification
//!    constant, the ciphers it offers, padding, and its BEP 3 handshake.
//! 4. B answers, encrypted, with the verification constant, the cipher it
//!    chose, and padding. Everything after is the ordinary peer protocol, RC4
//!    encrypted or plain as B chose.
//!
//! Neither side knows how much padding the other sent, so each finds the end
//! of it by searching for a value only the other could produce: B looks for
//! `HASH('req1', S)`, and A for the encrypted verification constant.
//!
//! The pieces with no I/O in them are in [`underpass_wire::mse`].

use std::io;
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use underpass_core::EncryptionMode;
use underpass_wire::mse::{
    self, Cipher, KeyExchange, CRYPTO_PLAINTEXT, CRYPTO_RC4, KEY_LEN, MAX_PAD, VC,
};
use underpass_wire::HANDSHAKE_LEN;

/// The info hashes of the torrents this process serves. An inbound encrypted
/// peer names its torrent only as a hash mixed with the shared secret, so the
/// receiver has to try the ones it has.
static TORRENTS: Mutex<Vec<[u8; 20]>> = Mutex::new(Vec::new());

/// Start answering encrypted peers that ask for `info_hash`.
pub(crate) fn register(info_hash: [u8; 20]) {
    if let Ok(mut torrents) = TORRENTS.lock() {
        torrents.push(info_hash);
    }
}

/// Undo one [`register`].
pub(crate) fn unregister(info_hash: [u8; 20]) {
    if let Ok(mut torrents) = TORRENTS.lock() {
        if let Some(i) = torrents.iter().position(|t| *t == info_hash) {
            torrents.swap_remove(i);
        }
    }
}

/// The served torrent an initiator's proof names, if any.
fn torrent_for(secret: &[u8; KEY_LEN], proof: &[u8]) -> Option<[u8; 20]> {
    let torrents = TORRENTS.lock().ok()?;
    torrents
        .iter()
        .find(|t| mse::torrent_proof(secret, t)[..] == *proof)
        .copied()
}

/// A connection the network thread is still setting up: a Tokio socket, or a
/// stream inside the VPN tunnel, which is polled.
pub(crate) enum Io {
    Tcp(tokio::net::TcpStream),
    Virtual(Box<dyn underpass_net::virtual_io::Stream>),
    /// A µTP connection on the shared UDP port (FR-16).
    Utp(crate::udp::UtpStream),
}

/// How often a tunnel stream with nothing ready is looked at again.
const VIRTUAL_POLL: Duration = Duration::from_millis(5);

impl Io {
    /// Read what is available, waiting for at least one byte. 0 is the end
    /// of the stream.
    pub(crate) async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Io::Tcp(s) => s.read(buf).await,
            Io::Utp(s) => s.read(buf).await,
            Io::Virtual(s) => loop {
                match s.read(buf) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        tokio::time::sleep(VIRTUAL_POLL).await
                    }
                    other => return other,
                }
            },
        }
    }

    pub(crate) async fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let mut got = 0;
        while got < buf.len() {
            match self.read(&mut buf[got..]).await? {
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                n => got += n,
            }
        }
        Ok(())
    }

    pub(crate) async fn write_all(&mut self, mut data: &[u8]) -> io::Result<()> {
        match self {
            Io::Tcp(s) => s.write_all(data).await,
            Io::Utp(s) => s.write_all(data).await,
            Io::Virtual(s) => {
                while !data.is_empty() {
                    match s.write(data) {
                        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                        Ok(n) => data = &data[n..],
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            tokio::time::sleep(VIRTUAL_POLL).await
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            }
        }
    }

    /// The remote address.
    pub(crate) fn peer(&self) -> io::Result<std::net::SocketAddr> {
        match self {
            Io::Tcp(s) => s.peer_addr(),
            Io::Virtual(s) => Ok(s.peer()),
            Io::Utp(s) => Ok(s.peer()),
        }
    }
}

/// What an encrypted handshake leaves behind.
pub(crate) struct Secured {
    /// The peer's BEP 3 handshake, decrypted.
    pub handshake: Vec<u8>,
    /// The ciphers for the rest of the connection. `None` when the two sides
    /// agreed to carry on in the clear after the obfuscated opening.
    pub cipher: Option<Box<Cipher>>,
    /// Bytes read past the peer's handshake, already decrypted. They are the
    /// start of its first message.
    pub leftover: Vec<u8>,
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Bytes read from the peer and not yet consumed. The handshake's fields
/// arrive in whatever segments the network chooses, so everything is read
/// into here and taken out by length.
#[derive(Default)]
struct Reader {
    buf: Vec<u8>,
    pos: usize,
}

impl Reader {
    fn unread(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    /// Read until at least `n` unconsumed bytes are held.
    async fn fill(&mut self, io: &mut Io, n: usize) -> io::Result<()> {
        let mut chunk = [0u8; 1024];
        while self.unread().len() < n {
            match io.read(&mut chunk).await? {
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                got => self.buf.extend_from_slice(&chunk[..got]),
            }
        }
        Ok(())
    }

    /// Consume the next `n` bytes.
    async fn take(&mut self, io: &mut Io, n: usize) -> io::Result<Vec<u8>> {
        self.fill(io, n).await?;
        let out = self.buf[self.pos..self.pos + n].to_vec();
        self.pos += n;
        Ok(out)
    }

    /// Skip the peer's padding: consume up to and including `marker`, which
    /// must start within [`MAX_PAD`] bytes of here.
    async fn skip_to(&mut self, io: &mut Io, marker: &[u8]) -> io::Result<()> {
        let limit = MAX_PAD + marker.len();
        loop {
            let unread = self.unread();
            let window = &unread[..unread.len().min(limit)];
            if let Some(at) = window.windows(marker.len()).position(|w| w == marker) {
                self.pos += at + marker.len();
                return Ok(());
            }
            if unread.len() >= limit {
                return Err(invalid("the peer's padding has no end"));
            }
            let more = unread.len() + 1;
            self.fill(io, more).await?;
        }
    }

    /// Everything read and not consumed.
    fn into_rest(mut self) -> Vec<u8> {
        self.buf.split_off(self.pos)
    }
}

fn be16(bytes: &[u8]) -> usize {
    u16::from_be_bytes([bytes[0], bytes[1]]) as usize
}

/// Run the exchange as the side that dialled, for the torrent `our_handshake`
/// names. Our handshake travels inside the exchange, so the peer's answer
/// carries its own.
pub(crate) async fn initiate(
    io: &mut Io,
    our_handshake: &[u8],
    mode: EncryptionMode,
) -> io::Result<Secured> {
    let info_hash: [u8; 20] = our_handshake
        .get(28..48)
        .and_then(|h| h.try_into().ok())
        .ok_or_else(|| invalid("our handshake is malformed"))?;

    let keys = KeyExchange::new();
    let mut opening = keys.public().to_vec();
    opening.extend_from_slice(&mse::random_pad());
    io.write_all(&opening).await?;

    let mut reader = Reader::default();
    let their_key = reader.take(io, KEY_LEN).await?;
    let secret = keys
        .secret(&their_key)
        .ok_or_else(|| invalid("the peer sent an unusable key"))?;
    let mut cipher = Cipher::new(&secret, &info_hash, true);

    // Requiring encryption means the data too, not just the opening.
    let provide = if mode == EncryptionMode::Required {
        CRYPTO_RC4
    } else {
        CRYPTO_RC4 | CRYPTO_PLAINTEXT
    };
    let mut body = Vec::with_capacity(16 + our_handshake.len());
    body.extend_from_slice(&VC);
    body.extend_from_slice(&provide.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes()); // no padding of our own here
    body.extend_from_slice(&(our_handshake.len() as u16).to_be_bytes());
    body.extend_from_slice(our_handshake);
    cipher.enc.apply(&mut body);
    let mut request = mse::req1(&secret).to_vec();
    request.extend_from_slice(&mse::torrent_proof(&secret, &info_hash));
    request.extend_from_slice(&body);
    io.write_all(&request).await?;

    // The peer's stream starts with the verification constant, encrypted;
    // that is where its padding ends.
    let mut marker = VC;
    cipher.dec.apply(&mut marker);
    reader.skip_to(io, &marker).await?;
    let mut head = reader.take(io, 6).await?;
    cipher.dec.apply(&mut head);
    let select = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let pad = be16(&head[4..]);
    if pad > MAX_PAD {
        return Err(invalid("the peer's padding is too long"));
    }
    let mut padding = reader.take(io, pad).await?;
    cipher.dec.apply(&mut padding);
    let rc4 = match select {
        CRYPTO_RC4 => true,
        CRYPTO_PLAINTEXT if provide & CRYPTO_PLAINTEXT != 0 => false,
        _ => return Err(invalid("the peer chose a cipher that was not offered")),
    };

    let mut handshake = reader.take(io, HANDSHAKE_LEN).await?;
    let mut leftover = reader.into_rest();
    if rc4 {
        cipher.dec.apply(&mut handshake);
        cipher.dec.apply(&mut leftover);
    }
    Ok(Secured {
        handshake,
        cipher: rc4.then(|| Box::new(cipher)),
        leftover,
    })
}

/// Run the exchange as the side that was dialled. `first` is what has already
/// been read from the peer, the start of its key.
pub(crate) async fn accept(io: &mut Io, first: &[u8], mode: EncryptionMode) -> io::Result<Secured> {
    let mut reader = Reader {
        buf: first.to_vec(),
        pos: 0,
    };
    let their_key = reader.take(io, KEY_LEN).await?;
    let keys = KeyExchange::new();
    let secret = keys
        .secret(&their_key)
        .ok_or_else(|| invalid("the peer sent an unusable key"))?;
    let mut reply = keys.public().to_vec();
    reply.extend_from_slice(&mse::random_pad());
    io.write_all(&reply).await?;

    reader.skip_to(io, &mse::req1(&secret)).await?;
    let proof = reader.take(io, 20).await?;
    let info_hash =
        torrent_for(&secret, &proof).ok_or_else(|| invalid("the peer wants an unknown torrent"))?;
    let mut cipher = Cipher::new(&secret, &info_hash, false);

    let mut head = reader.take(io, VC.len() + 6).await?;
    cipher.dec.apply(&mut head);
    if head[..VC.len()] != VC {
        return Err(invalid("the peer's stream does not decrypt"));
    }
    let provide = u32::from_be_bytes([head[8], head[9], head[10], head[11]]);
    let pad = be16(&head[12..]);
    if pad > MAX_PAD {
        return Err(invalid("the peer's padding is too long"));
    }
    let mut tail = reader.take(io, pad + 2).await?;
    cipher.dec.apply(&mut tail);
    // What the peer sent along with the exchange: normally its handshake.
    let mut payload = reader.take(io, be16(&tail[pad..])).await?;
    cipher.dec.apply(&mut payload);

    let rc4 = if provide & CRYPTO_RC4 != 0 {
        true
    } else if provide & CRYPTO_PLAINTEXT != 0 && mode != EncryptionMode::Required {
        false
    } else {
        return Err(invalid("the peer offers no acceptable cipher"));
    };
    let select = if rc4 { CRYPTO_RC4 } else { CRYPTO_PLAINTEXT };
    let mut answer = VC.to_vec();
    answer.extend_from_slice(&select.to_be_bytes());
    answer.extend_from_slice(&0u16.to_be_bytes());
    cipher.enc.apply(&mut answer);
    io.write_all(&answer).await?;

    // From here on the stream is the peer protocol, in the chosen cipher.
    let mut rest = reader.into_rest();
    if rc4 {
        cipher.dec.apply(&mut rest);
    }
    payload.extend_from_slice(&rest);
    let mut chunk = [0u8; HANDSHAKE_LEN];
    while payload.len() < HANDSHAKE_LEN {
        let want = HANDSHAKE_LEN - payload.len();
        match io.read(&mut chunk[..want]).await? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            got => {
                if rc4 {
                    cipher.dec.apply(&mut chunk[..got]);
                }
                payload.extend_from_slice(&chunk[..got]);
            }
        }
    }
    let leftover = payload.split_off(HANDSHAKE_LEN);
    // The handshake must ask for the torrent the exchange was keyed with.
    if payload[28..48] != info_hash {
        return Err(invalid("the handshake names another torrent"));
    }
    Ok(Secured {
        handshake: payload,
        cipher: rc4.then(|| Box::new(cipher)),
        leftover,
    })
}
