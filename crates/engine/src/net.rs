//! The process's network runtime: one thread that does every slow socket step
//! concurrently, so the engine thread never waits on a peer (FR-26, NFR-13).
//!
//! A BitTorrent swarm is mostly unreachable addresses. Dialling them one at a
//! time with a blocking `connect_timeout` spent the engine's whole tick inside
//! timeouts: 250 tracker peers took about twenty minutes to try, and nothing
//! else (reads, writes, the window's rows) ran in the meantime. Here a dial or
//! an inbound handshake is a task on a current-thread Tokio runtime, many run
//! at once, and the finished connection stays on the runtime as a
//! [`PeerLink`]: two tasks that read and write it, and wake the engine when
//! there is something to do (PLAN-architecture.md A3).
//!
//! The runtime also owns a small blocking pool for work that has no async form,
//! such as a tracker announce, so that too stays off the engine thread.
//!
//! One thread plus at most [`MAX_BLOCKING_THREADS`] pool threads, started on
//! first use, keeps the process inside its thread budget (NFR-13).

use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::Sender;
use std::sync::OnceLock;
use std::time::Duration;
use underpass_core::EncryptionMode;

use crate::link::PeerLink;
use crate::mse::{Io, Secured};

/// How long a TCP connect may take before the peer counts as unreachable.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a connected peer has to send its 68-byte handshake.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Threads the blocking pool may grow to. Announces are the main user, and two
/// is enough for them not to queue behind one slow tracker.
pub const MAX_BLOCKING_THREADS: usize = 2;

/// A finished outbound dial: the connection with both handshakes exchanged,
/// or why it failed.
pub struct DialOutcome {
    pub addr: SocketAddr,
    /// The connection and the peer's handshake bytes. The link carries the
    /// cipher when the peer agreed to encryption, and anything the peer sent
    /// after its handshake is waiting in it.
    pub result: Result<(PeerLink, Vec<u8>), String>,
}

/// A finished inbound handshake read: the connection and the peer's
/// handshake, which names the torrent it wants.
pub struct InboundOutcome {
    pub from: SocketAddr,
    pub transport: PeerLink,
    pub handshake: Vec<u8>,
}

/// Called after a dial or an inbound handshake finishes, so a waiting engine
/// thread looks at once instead of at its next deadline
/// (PLAN-architecture.md A2).
pub type Wake = std::sync::Arc<dyn Fn() + Send + Sync>;

static WAKE: std::sync::Mutex<Option<Wake>> = std::sync::Mutex::new(None);

/// Set (or clear) what is called when network work finishes.
pub fn set_waker(wake: Option<Wake>) {
    *WAKE.lock().unwrap_or_else(|e| e.into_inner()) = wake;
}

pub(crate) fn wake() {
    let wake = WAKE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(wake) = wake {
        wake();
    }
}

/// Drive the embedded VPN stack (packets in and out, timers) from a task on
/// the network thread, every 2 ms while there is one, so the engine thread
/// does not have to (PLAN-architecture.md A2). Returns false when the
/// runtime is unavailable. Called once, at start.
pub fn spawn_stack_pump() -> bool {
    let Some(rt) = handle() else {
        return false;
    };
    rt.spawn(async {
        loop {
            let stack = underpass_net::stack();
            if stack.embedded() {
                let revision = stack.revision();
                stack.pump();
                // A tunnel that came up or went down changes what the engine
                // may do, so it looks now.
                if stack.revision() != revision {
                    wake();
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            } else {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    });
    true
}

/// The handle to the network thread's runtime, started on first use.
pub(crate) fn handle() -> Option<&'static tokio::runtime::Handle> {
    static HANDLE: OnceLock<Option<tokio::runtime::Handle>> = OnceLock::new();
    HANDLE
        .get_or_init(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .max_blocking_threads(MAX_BLOCKING_THREADS)
                .thread_name("underpass-net-pool")
                .build();
            let runtime = match runtime {
                Ok(r) => r,
                Err(e) => {
                    underpass_log::error!("cannot start the network runtime: {e}");
                    return None;
                }
            };
            let handle = runtime.handle().clone();
            // The runtime runs its spawned tasks only while something is
            // blocked on it, so this thread parks on a future that never ends.
            let spawned = std::thread::Builder::new()
                .name("underpass-net".into())
                .spawn(move || runtime.block_on(std::future::pending::<()>()));
            match spawned {
                Ok(_) => Some(handle),
                Err(e) => {
                    underpass_log::error!("cannot start the network thread: {e}");
                    None
                }
            }
        })
        .as_ref()
}

/// Dial `addr`, send `handshake`, and read the peer's handshake back, all off
/// the caller's thread. The outcome arrives on `done`.
///
/// Returns false when the runtime is unavailable, in which case nothing will
/// arrive and the caller should treat the dial as failed.
pub fn spawn_dial(addr: SocketAddr, handshake: Vec<u8>, done: Sender<DialOutcome>, mode: EncryptionMode) -> bool {
    spawn_dial_over(addr, handshake, done, false, mode)
}

/// [`spawn_dial`], over µTP when `utp` is set and µTP may be used
/// ([`crate::udp::enabled`]), else over TCP (FR-16).
/// `mode` is how the connection uses encryption (FR-24).
pub fn spawn_dial_over(
    addr: SocketAddr,
    handshake: Vec<u8>,
    done: Sender<DialOutcome>,
    utp: bool,
    mode: EncryptionMode,
) -> bool {
    let Some(rt) = handle() else {
        return false;
    };
    let utp = utp && crate::udp::enabled();
    rt.spawn(async move {
        let result = dial(addr, &handshake, utp, mode).await;
        // The session may have gone (a removed torrent); that is not an error.
        let _ = done.send(DialOutcome { addr, result });
        wake();
    });
    true
}

/// Open a connection to `addr`: over µTP when `utp` is set, else TCP,
/// through the VPN tunnel when there is one.
async fn connect(addr: SocketAddr, utp: bool) -> Result<Io, String> {
    if utp {
        return match tokio::time::timeout(CONNECT_TIMEOUT, crate::udp::connect(addr)).await {
            Ok(Ok(stream)) => Ok(Io::Utp(stream)),
            Ok(Err(e)) => Err(format!("µTP: {e}")),
            Err(_) => Err("µTP connect timed out".to_string()),
        };
    }
    if let Some(result) = underpass_net::stack().virtual_tcp(addr) {
        return result.map(Io::Virtual).map_err(|e| e.to_string());
    }
    let socket = underpass_net::stack().tcp_socket(addr).map_err(|e| e.to_string())?;
    match tokio::time::timeout(CONNECT_TIMEOUT, socket.connect(addr)).await {
        Ok(Ok(stream)) => {
            stream.set_nodelay(true).ok();
            Ok(Io::Tcp(stream))
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("connect timed out".to_string()),
    }
}

/// How long the handshakes may take on `io`. A tunnel stream connects as
/// part of its first write, so its connect time is counted in.
fn handshake_timeout(io: &Io) -> Duration {
    match io {
        Io::Tcp(_) | Io::Utp(_) => HANDSHAKE_TIMEOUT,
        Io::Virtual(_) => CONNECT_TIMEOUT + HANDSHAKE_TIMEOUT,
    }
}

/// Why a handshake attempt failed, kept apart so a timeout is not retried.
enum Failed {
    Timeout,
    Other(String),
}

impl Failed {
    fn text(self) -> String {
        match self {
            Failed::Timeout => "handshake timed out".to_string(),
            Failed::Other(why) => why,
        }
    }
}

/// Run one handshake attempt under its deadline, then hand the socket to a
/// [`PeerLink`]'s tasks.
async fn finish<F>(mut io: Io, attempt: F) -> Result<(PeerLink, Vec<u8>), Failed>
where
    F: AsyncFnOnce(&mut Io) -> std::io::Result<Secured>,
{
    let secured = match tokio::time::timeout(handshake_timeout(&io), attempt(&mut io)).await {
        Ok(Ok(secured)) => secured,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(Failed::Other("the peer closed the connection".to_string()))
        }
        Ok(Err(e)) => return Err(Failed::Other(e.to_string())),
        Err(_) => return Err(Failed::Timeout),
    };
    let peer = io.peer().map_err(|e| Failed::Other(e.to_string()))?;
    let rt = tokio::runtime::Handle::current();
    let link = PeerLink::start(io, secured.cipher, secured.leftover, peer, &rt);
    Ok((link, secured.handshake))
}

/// Exchange plain BEP 3 handshakes. Exactly the handshake is read: anything
/// the peer sent after it stays in the socket for the transport (FR-15).
async fn plain_exchange(io: &mut Io, handshake: &[u8]) -> std::io::Result<Secured> {
    io.write_all(handshake).await?;
    let mut theirs = vec![0u8; underpass_wire::HANDSHAKE_LEN];
    io.read_exact(&mut theirs).await?;
    Ok(Secured {
        handshake: theirs,
        cipher: None,
        leftover: Vec::new(),
    })
}

async fn dial(
    addr: SocketAddr,
    handshake: &[u8],
    utp: bool,
    mode: EncryptionMode,
) -> Result<(PeerLink, Vec<u8>), String> {
    if mode != EncryptionMode::Off {
        let io = connect(addr, utp).await?;
        match finish(io, async |io| crate::mse::initiate(io, handshake, mode).await).await {
            Ok(done) => return Ok(done),
            // A peer that accepted the connection and then said nothing will
            // not answer a plain handshake either.
            Err(Failed::Timeout) => return Err(Failed::Timeout.text()),
            Err(Failed::Other(why)) if mode == EncryptionMode::Required => {
                return Err(format!("no encrypted connection: {why}"))
            }
            // A client without encryption drops the unfamiliar opening, so
            // the peer is dialled again in the clear.
            Err(Failed::Other(_)) => {}
        }
    }
    let io = connect(addr, utp).await?;
    finish(io, async |io| plain_exchange(io, handshake).await)
        .await
        .map_err(Failed::text)
}

/// Read what an inbound peer opens with: a plain handshake, or the encrypted
/// exchange and then its handshake.
async fn receive(io: &mut Io, mode: EncryptionMode) -> std::io::Result<Secured> {
    let refused = |what| std::io::Error::new(std::io::ErrorKind::InvalidData, what);
    // A plain handshake starts with the protocol's name; an encrypted peer
    // starts with a key, which is random.
    let mut first = [0u8; 1 + underpass_wire::PROTOCOL.len()];
    io.read_exact(&mut first).await?;
    if first[0] as usize == underpass_wire::PROTOCOL.len() && first[1..] == underpass_wire::PROTOCOL[..] {
        if mode == EncryptionMode::Required {
            return Err(refused("plain connections are not accepted"));
        }
        let mut theirs = first.to_vec();
        theirs.resize(underpass_wire::HANDSHAKE_LEN, 0);
        io.read_exact(&mut theirs[first.len()..]).await?;
        return Ok(Secured {
            handshake: theirs,
            cipher: None,
            leftover: Vec::new(),
        });
    }
    if mode == EncryptionMode::Off {
        return Err(refused("encrypted connections are not accepted"));
    }
    crate::mse::accept(io, &first, mode).await
}

/// Read an accepted peer's opening off the caller's thread and deliver the
/// connection on `done`; a peer that never completes it is simply dropped.
pub(crate) fn spawn_receive(
    io: Io,
    from: SocketAddr,
    done: Sender<InboundOutcome>,
    rt: &tokio::runtime::Handle,
    mode: EncryptionMode,
) {
    rt.spawn(async move {
        if let Ok((transport, handshake)) = finish(io, async |io| receive(io, mode).await).await {
            let _ = done.send(InboundOutcome {
                from,
                transport,
                handshake,
            });
            wake();
        }
    });
}

/// Read an accepted peer's handshake off the caller's thread. The outcome
/// arrives on `done`; a peer that never sends one is simply dropped.
pub fn spawn_inbound(
    stream: TcpStream,
    from: SocketAddr,
    done: Sender<InboundOutcome>,
    mode: EncryptionMode,
) -> bool {
    let Some(rt) = handle() else {
        return false;
    };
    rt.spawn(async move {
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let Ok(stream) = tokio::net::TcpStream::from_std(stream) else {
            return;
        };
        if let Some(rt) = handle() {
            spawn_receive(Io::Tcp(stream), from, done, rt, mode);
        }
    });
    true
}

/// Run blocking work (a tracker announce, say) on the network runtime's small
/// pool instead of the caller's thread.
///
/// When the runtime is unavailable the work is handed back unrun, so the
/// caller can still do it itself rather than lose whatever state it owns.
pub fn spawn_blocking<F>(work: F) -> Result<(), F>
where
    F: FnOnce() + Send + 'static,
{
    let Some(rt) = handle() else {
        return Err(work);
    };
    rt.spawn_blocking(work);
    Ok(())
}

pub(crate) fn read_virtual_handshake(
    stream: Box<dyn underpass_net::virtual_io::Stream>,
    done: Sender<InboundOutcome>,
    mode: EncryptionMode,
) {
    if let Some(rt) = handle() {
        let from = stream.peer();
        spawn_receive(Io::Virtual(stream), from, done, rt, mode);
    }
}
