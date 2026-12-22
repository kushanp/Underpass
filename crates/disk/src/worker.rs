//! The disk worker: hashing and writing finished pieces off the engine thread
//! (REQUIREMENTS.md §6.1, D-8; PLAN-architecture.md A1).
//!
//! The engine hands a finished piece over as a [`PieceJob`]. The worker
//! hashes it, writes it, and answers with a [`PieceResult`]: `Verified`,
//! `Rejected` or `DiskFault`. Until then the piece is *pending* in the engine:
//! not requested again and not announced. Its buffer keeps its block budget
//! reservation while it waits, so a slow disk slows new requests through the
//! same budget that limits open pieces.
//!
//! A piece is announced to peers once it is written, but it is recorded as
//! held in the database only once it is *durable*: every
//! [`SYNC_EVERY`] or [`SYNC_BYTES`] of writes (or as [`set_sync_policy`]
//! says), and on [`DiskWorker::drain`],
//! the worker calls `sync_data` on the files it wrote and answers `Durable`
//! with the pieces that are now on disk for certain.
//!
//! One worker serves every torrent. Each torrent holds a [`DiskClient`] with
//! its own answer channel, which the engine polls on its own thread.
//!
//! It also reads the blocks peers ask for ([`ReadJob`], answered with
//! [`PieceResult::Block`]), so a cold read does not hold up the engine
//! (PLAN-architecture.md A3).

use crate::{PieceAssembler, PieceStore};
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use underpass_hash::PieceVerdict;

/// How long written data may wait before it is synced and reported durable,
/// by default ([`underpass_core::tuning::SYNC_SECONDS`]).
pub const SYNC_EVERY: Duration = Duration::from_secs(underpass_core::tuning::SYNC_SECONDS.default);
/// How many bytes may be written before a sync, whatever the time, by
/// default ([`underpass_core::tuning::SYNC_BYTES`]).
pub const SYNC_BYTES: u64 = underpass_core::tuning::SYNC_BYTES.default;

static SYNC_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(SYNC_EVERY.as_secs());
static SYNC_AFTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(SYNC_BYTES);

/// Set how often the worker syncs: every `seconds`, or after `bytes` of
/// writes, whichever comes first. Each is held to its bounds; the next sync
/// that falls due follows it.
pub fn set_sync_policy(seconds: u64, bytes: u64) {
    use underpass_core::tuning;
    SYNC_SECS.store(tuning::SYNC_SECONDS.clamp(seconds), std::sync::atomic::Ordering::Relaxed);
    SYNC_AFTER.store(tuning::SYNC_BYTES.clamp(bytes), std::sync::atomic::Ordering::Relaxed);
}

/// The sync interval and byte count in force.
pub fn sync_policy() -> (Duration, u64) {
    (
        Duration::from_secs(SYNC_SECS.load(std::sync::atomic::Ordering::Relaxed)),
        SYNC_AFTER.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// A finished piece, handed over for hashing and writing.
pub struct PieceJob {
    pub store: Arc<PieceStore>,
    /// The assembled bytes, still holding their budget reservation.
    pub assembler: PieceAssembler,
    pub v1: Option<[u8; 20]>,
    /// The piece's v2 hash, for a v2-only torrent or a hybrid with layers.
    pub v2: Option<underpass_hash::V2Piece>,
    /// Files that must already hold verified bytes, from
    /// [`PieceStore::verified_needs`]: writing into a file that was deleted
    /// would recreate it and wipe the pieces still marked held.
    pub needs: Option<Vec<(usize, u64)>>,
    /// Hash each block as well, for finding a bad sender
    /// (PLAN-banning.md): asked for when the piece has several senders, or
    /// a failed copy of it is on record.
    pub block_hashes: bool,
}

/// A block a peer asked for, to be read for uploading.
#[derive(Clone)]
pub struct ReadJob {
    pub store: Arc<PieceStore>,
    /// The asking connection, handed back with the data.
    pub peer: u32,
    pub piece: u32,
    pub begin: u32,
    pub length: u32,
}

impl ReadJob {
    /// Read the block: the whole of the work, shared with the inline path.
    pub fn read(&self) -> PieceResult {
        let data = self
            .store
            .read_span_required(self.piece, self.begin, self.length)
            .map_err(|e| e.to_string());
        PieceResult::Block { peer: self.peer, piece: self.piece, begin: self.begin, length: self.length, data }
    }
}

impl PieceJob {
    pub fn piece(&self) -> u32 {
        self.assembler.piece()
    }
}

/// The answer for a piece, or a durability report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PieceResult {
    /// Hashed correctly and written. `unreconcilable` marks a hybrid piece
    /// that matched its v1 hash but not its v2 one (FR-3): the data is what
    /// the v1 half describes, so it is kept, and the torrent is flagged.
    /// `block_hashes` holds each block's SHA-1 when the job asked for them.
    Verified { piece: u32, length: u64, unreconcilable: bool, block_hashes: Option<Vec<[u8; 20]>> },
    /// Failed its hash; nothing was written (NFR-23). `block_hashes` as
    /// for `Verified`.
    Rejected { piece: u32, block_hashes: Option<Vec<[u8; 20]>> },
    /// Could not be written: a file vanished, or the disk refused the write.
    DiskFault { piece: u32, reason: String },
    /// These pieces' data has been synced to disk and may be recorded.
    Durable { pieces: Vec<u32> },
    /// A sync failed. The pieces it covered stay unrecorded.
    SyncFault { reason: String },
    /// A block read for `peer`, or why it could not be.
    Block { peer: u32, piece: u32, begin: u32, length: u32, data: Result<Vec<u8>, String> },
}

/// Hash and write one piece. This is the whole of the work, shared by the
/// worker and by an engine with no worker, which does it inline.
pub fn process(job: PieceJob) -> PieceResult {
    let PieceJob { store, assembler, v1, v2, needs, block_hashes } = job;
    let piece = assembler.piece();
    let length = assembler.bytes().len() as u64;
    let verdict = assembler.verify_both(store.geometry().piece_length, v1.as_ref(), v2.as_ref());
    let block_hashes = block_hashes.then(|| assembler.block_hashes());
    if verdict == PieceVerdict::Invalid {
        return PieceResult::Rejected { piece, block_hashes };
    }
    let unreconcilable = verdict == PieceVerdict::Unreconcilable;
    let written = store
        .check_verified(&needs)
        .and_then(|()| assembler.commit(&store));
    match written {
        Ok(()) => PieceResult::Verified { piece, length, unreconcilable, block_hashes },
        Err(e) => PieceResult::DiskFault { piece, reason: e.to_string() },
    }
}

/// Called after the worker answers, so a waiting engine thread looks at once
/// (PLAN-architecture.md A2).
pub type Wake = Arc<dyn Fn() + Send + Sync>;

enum Msg {
    Piece { job: PieceJob, reply: Sender<PieceResult> },
    Read { job: ReadJob, reply: Sender<PieceResult> },
    SetWake(Option<Wake>),
    /// Finish every job sent before this one, sync, report, then answer.
    Drain { done: Sender<()> },
    Stop,
}

/// A torrent's handle on the disk worker.
pub struct DiskClient {
    jobs: Sender<Msg>,
    reply: Sender<PieceResult>,
    answers: Receiver<PieceResult>,
}

impl DiskClient {
    fn new(jobs: Sender<Msg>) -> Self {
        let (reply, answers) = mpsc::channel();
        Self { jobs, reply, answers }
    }

    /// Hand a piece over. `Err` gives the job back when the worker is gone,
    /// so the caller can do it inline instead.
    pub fn submit(&self, job: PieceJob) -> Result<(), Box<PieceJob>> {
        self.jobs
            .send(Msg::Piece { job, reply: self.reply.clone() })
            .map_err(|mpsc::SendError(msg)| match msg {
                Msg::Piece { job, .. } => Box::new(job),
                _ => unreachable!("a piece was sent"),
            })
    }

    /// Ask for a block to be read. `Err` gives the job back when the worker
    /// is gone, so the caller can read it inline.
    pub fn read(&self, job: ReadJob) -> Result<(), ReadJob> {
        self.jobs
            .send(Msg::Read { job, reply: self.reply.clone() })
            .map_err(|mpsc::SendError(msg)| match msg {
                Msg::Read { job, .. } => job,
                _ => unreachable!("a read was sent"),
            })
    }

    /// The next answer, if one has arrived.
    pub fn try_answer(&self) -> Option<PieceResult> {
        self.answers.try_recv().ok()
    }

    /// Wait until the worker has finished every job sent so far and synced
    /// it, up to `timeout`. True when it finished; the answers are then
    /// waiting in [`try_answer`](Self::try_answer).
    pub fn drain(&self, timeout: Duration) -> bool {
        let (done, wait) = mpsc::channel();
        if self.jobs.send(Msg::Drain { done }).is_err() {
            return true;
        }
        wait.recv_timeout(timeout).is_ok()
    }
}

/// The one disk thread.
pub struct DiskWorker {
    jobs: Sender<Msg>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Tells this worker's global install apart from another's.
    id: u64,
}

impl DiskWorker {
    /// Start the worker thread, named `underpass-disk`.
    pub fn spawn() -> std::io::Result<Self> {
        let (jobs, inbox) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("underpass-disk".into())
            .spawn(move || run(inbox))?;
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Self { jobs, thread: Some(thread), id })
    }

    /// A handle for one torrent.
    pub fn client(&self) -> DiskClient {
        DiskClient::new(self.jobs.clone())
    }

    /// Finish everything queued, sync it and report it, up to `timeout`.
    pub fn drain(&self, timeout: Duration) -> bool {
        DiskClient::new(self.jobs.clone()).drain(timeout)
    }

    /// Call `wake` after every answer.
    pub fn set_waker(&self, wake: Option<Wake>) {
        let _ = self.jobs.send(Msg::SetWake(wake));
    }

    /// Make this the worker every engine created from now on uses (see
    /// [`global_client`]). The host does this once at start; an engine made
    /// without one, as in tests, hashes and writes inline.
    pub fn install_global(&self) {
        *GLOBAL.lock().unwrap_or_else(|e| e.into_inner()) = Some((self.id, self.jobs.clone()));
    }
}

/// The installed worker's queue, if any.
static GLOBAL: Mutex<Option<(u64, Sender<Msg>)>> = Mutex::new(None);

/// A client of the installed worker, or `None` when none is installed.
pub fn global_client() -> Option<DiskClient> {
    let (_, jobs) = GLOBAL.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    Some(DiskClient::new(jobs))
}

impl Drop for DiskWorker {
    fn drop(&mut self) {
        {
            let mut global = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
            if global.as_ref().is_some_and(|(id, _)| *id == self.id) {
                *global = None;
            }
        }
        let _ = self.jobs.send(Msg::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Pieces written for one torrent's store and not yet synced.
struct Unsynced {
    store: Arc<PieceStore>,
    reply: Sender<PieceResult>,
    pieces: Vec<u32>,
}

fn run(inbox: Receiver<Msg>) {
    // Keyed by the store's address: one entry per torrent's files.
    let mut unsynced: HashMap<usize, Unsynced> = HashMap::new();
    let mut bytes_since_sync = 0u64;
    let mut sync_due: Option<Instant> = None;
    let mut wake: Option<Wake> = None;
    let woke = |wake: &Option<Wake>| {
        if let Some(wake) = wake {
            wake();
        }
    };
    // Answers since the engine was last woken. It is woken once the queue is
    // empty, or after [`WAKE_AFTER`] of work, not once per 16 KiB read.
    let mut owed: Option<Instant> = None;
    loop {
        if let Some(since) = owed {
            match inbox.try_recv() {
                Ok(msg) if since.elapsed() < WAKE_AFTER => {
                    handle(msg, &mut unsynced, &mut bytes_since_sync, &mut sync_due, &mut wake, &mut owed);
                    continue;
                }
                Ok(msg) => {
                    woke(&wake);
                    owed = None;
                    if !handle(msg, &mut unsynced, &mut bytes_since_sync, &mut sync_due, &mut wake, &mut owed) {
                        return;
                    }
                    continue;
                }
                Err(_) => {
                    woke(&wake);
                    owed = None;
                }
            }
        }
        let msg = match sync_due {
            Some(due) => match inbox.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(msg) => Some(msg),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Msg::Stop),
            },
            None => Some(inbox.recv().unwrap_or(Msg::Stop)),
        };
        match msg {
            Some(msg) => {
                if !handle(msg, &mut unsynced, &mut bytes_since_sync, &mut sync_due, &mut wake, &mut owed) {
                    return;
                }
            }
            None => {
                sync_all(&mut unsynced);
                bytes_since_sync = 0;
                sync_due = None;
                woke(&wake);
            }
        }
    }
}

/// The longest the worker keeps answers before waking the engine while more
/// jobs are queued.
const WAKE_AFTER: Duration = Duration::from_millis(1);

/// Do one message's work. False on `Stop`.
fn handle(
    msg: Msg,
    unsynced: &mut HashMap<usize, Unsynced>,
    bytes_since_sync: &mut u64,
    sync_due: &mut Option<Instant>,
    wake: &mut Option<Wake>,
    owed: &mut Option<Instant>,
) -> bool {
    match msg {
        Msg::Piece { job, reply } => {
            let store = job.store.clone();
            let answer = process(job);
            if let PieceResult::Verified { piece, length, .. } = &answer {
                let key = Arc::as_ptr(&store) as usize;
                unsynced
                    .entry(key)
                    .or_insert_with(|| Unsynced { store, reply: reply.clone(), pieces: Vec::new() })
                    .pieces
                    .push(*piece);
                *bytes_since_sync += length;
                sync_due.get_or_insert_with(|| Instant::now() + sync_policy().0);
            }
            let _ = reply.send(answer);
            if *bytes_since_sync >= sync_policy().1 {
                sync_all(unsynced);
                *bytes_since_sync = 0;
                *sync_due = None;
            }
            owed.get_or_insert_with(Instant::now);
        }
        Msg::Read { job, reply } => {
            let _ = reply.send(job.read());
            owed.get_or_insert_with(Instant::now);
        }
        Msg::SetWake(new) => *wake = new,
        Msg::Drain { done } => {
            sync_all(unsynced);
            *bytes_since_sync = 0;
            *sync_due = None;
            let _ = done.send(());
        }
        Msg::Stop => {
            sync_all(unsynced);
            return false;
        }
    }
    true
}

/// Sync every store with unsynced pieces and report them durable.
fn sync_all(unsynced: &mut HashMap<usize, Unsynced>) {
    for (_, entry) in unsynced.drain() {
        let answer = match entry.store.sync_dirty() {
            Ok(()) => PieceResult::Durable { pieces: entry.pieces },
            Err(e) => PieceResult::SyncFault { reason: e.to_string() },
        };
        let _ = entry.reply.send(answer);
    }
}

/// A disk worker a test drives by hand: it sees each job and answers when it
/// chooses, so late, failed and out-of-order answers can be tested.
pub struct ManualDisk {
    inbox: Receiver<Msg>,
    /// The client's answer channel, learned from the first job.
    reply: Mutex<Option<Sender<PieceResult>>>,
}

impl ManualDisk {
    /// A client wired to a hand-driven worker.
    pub fn new() -> (DiskClient, ManualDisk) {
        let (jobs, inbox) = mpsc::channel();
        let client = DiskClient::new(jobs);
        let reply = client.reply.clone();
        (client, ManualDisk { inbox, reply: Mutex::new(Some(reply)) })
    }

    /// The next piece handed over, if any. A drain request is answered at
    /// once, as if the worker were idle, and so is a read.
    pub fn next_job(&self) -> Option<PieceJob> {
        loop {
            match self.inbox.try_recv().ok()? {
                Msg::Piece { job, .. } => return Some(job),
                Msg::Read { job, reply } => {
                    let _ = reply.send(job.read());
                }
                Msg::Drain { done } => {
                    let _ = done.send(());
                }
                Msg::Stop => return None,
                Msg::SetWake(_) => {}
            }
        }
    }

    /// Answer as the worker would.
    pub fn answer(&self, result: PieceResult) {
        if let Some(reply) = self.reply.lock().ok().and_then(|r| r.clone()) {
            let _ = reply.send(result);
        }
    }

    /// Do the job as the real worker would (hash and write), but answer only
    /// when the test sends the result with [`answer`](Self::answer).
    pub fn process(&self, job: PieceJob) -> PieceResult {
        process(job)
    }
}

impl std::fmt::Debug for PieceJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PieceJob").field("piece", &self.piece()).finish()
    }
}

