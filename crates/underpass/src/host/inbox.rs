//! The engine thread's one inbox (PLAN-architecture.md A2).
//!
//! Commands from the window or stdin and RPC calls arrive as events here.
//! Everything else that finishes off the engine thread (a dial, an inbound
//! handshake, a disk answer, a fetched `.torrent`, an announce, a check) keeps
//! its own channel and sends a [`Event::Wake`] after it, so the engine waits
//! on this queue alone and looks at once, rather than polling every source
//! and sleeping out a fixed tick.

use std::sync::{Arc, mpsc};
use underpass_model::Command;
use super::rpc::RpcCall;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

pub(super) enum Event {
    /// A user action, from the window, stdin or a plugin.
    Command(Command),
    /// An RPC request, answered on the engine thread (FR-57).
    Rpc(RpcCall),
    /// Something finished on another thread; its result is waiting on its own
    /// channel.
    Wake,
}

/// The sending side of the inbox, cheap to clone.
///
/// Wakes are coalesced: while one is queued and not yet taken, another adds
/// nothing, so a burst of finished dials or disk answers is one event.
#[derive(Clone)]
pub(super) struct Waker {
    tx: mpsc::Sender<Event>,
    pending: Arc<AtomicBool>,
}

impl Waker {
    /// Queue an event. False when the engine thread has gone.
    pub(super) fn send(&self, event: Event) -> bool {
        self.tx.send(event).is_ok()
    }

    /// Ask the engine thread to look at its other channels.
    pub(super) fn wake(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(Event::Wake);
        }
    }

    /// Called by the engine thread when it takes a wake, before it looks, so
    /// anything finishing while it looks wakes it again.
    pub(super) fn taken(&self) {
        self.pending.store(false, Ordering::Release);
    }

    /// The window's and stdin's way in.
    pub(super) fn commands(&self) -> underpass_model::CommandSender {
        let tx = self.tx.clone();
        underpass_model::CommandSender::new(move |command| tx.send(Event::Command(command)).is_ok())
    }

    /// The same wake as a plain callback, for the engine and disk crates.
    pub(super) fn as_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        let waker = self.clone();
        Arc::new(move || waker.wake())
    }
}

/// A new inbox.
pub(super) fn inbox() -> (Waker, mpsc::Receiver<Event>) {
    let (tx, rx) = mpsc::channel();
    (Waker { tx, pending: Arc::new(AtomicBool::new(false)) }, rx)
}

/// The engine thread's waker, for work started deep inside the host (fetches,
/// announces, checks) that has no handle to pass it down.
static WAKER: OnceLock<Waker> = OnceLock::new();

/// Make `waker` the one [`wake_engine`] uses, and the one the network
/// runtime and the disk worker call. Once per process.
pub(super) fn install(waker: &Waker) {
    let _ = WAKER.set(waker.clone());
    underpass_engine::net::set_waker(Some(waker.as_fn()));
}

/// Wake the engine thread, if it is running.
pub(super) fn wake_engine() {
    if let Some(waker) = WAKER.get() {
        waker.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakes_are_coalesced_until_taken() {
        let (waker, rx) = inbox();
        waker.wake();
        waker.wake();
        waker.wake();
        assert!(matches!(rx.try_recv(), Ok(Event::Wake)));
        assert!(rx.try_recv().is_err(), "one wake for the burst");
        waker.taken();
        waker.wake();
        assert!(matches!(rx.try_recv(), Ok(Event::Wake)));
    }

    #[test]
    fn commands_arrive_as_events() {
        let (waker, rx) = inbox();
        let commands = waker.commands();
        commands.send(Command::PauseAll).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Event::Command(Command::PauseAll))));
        drop(rx);
        assert!(commands.send(Command::PauseAll).is_err());
    }
}
