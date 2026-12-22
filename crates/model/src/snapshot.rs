//! The latest view model, handed from the engine to the window (FR-43).
//!
//! A queue of snapshots grows whenever the window is not draining it: behind
//! a modal dialog, or while it is busy. A slot holds only the newest; the
//! engine replaces it and the window takes it. When the slot goes from empty
//! to full the window is told once, through a callback it registers (a
//! posted message), so a modal dialog's own message loop delivers it and the
//! list behind the dialog keeps updating.

use crate::ViewModel;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type Notify = Box<dyn Fn() + Send + Sync>;

struct Slot {
    latest: Mutex<Option<ViewModel>>,
    /// The reader is gone: the window has closed.
    closed: AtomicBool,
    notify: Mutex<Option<Notify>>,
}

/// A slot for snapshots, as the engine's end and the window's.
pub fn snapshot_slot() -> (SnapshotWriter, SnapshotReader) {
    let slot = Arc::new(Slot {
        latest: Mutex::new(None),
        closed: AtomicBool::new(false),
        notify: Mutex::new(None),
    });
    (SnapshotWriter(slot.clone()), SnapshotReader(slot))
}

/// The engine's end.
#[derive(Clone)]
pub struct SnapshotWriter(Arc<Slot>);

impl SnapshotWriter {
    /// Replace the snapshot waiting, if any. False once the window has
    /// closed, which tells the engine to stop.
    pub fn publish(&self, view: ViewModel) -> bool {
        if self.0.closed.load(Ordering::Acquire) {
            return false;
        }
        let was_empty = self
            .0
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(view)
            .is_none();
        // One wake per snapshot taken, however many were published meanwhile.
        if was_empty {
            if let Some(notify) = &*self.0.notify.lock().unwrap_or_else(|e| e.into_inner()) {
                notify();
            }
        }
        true
    }
}

impl std::fmt::Debug for SnapshotWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SnapshotWriter")
    }
}

/// The window's end. Dropping it closes the slot.
pub struct SnapshotReader(Arc<Slot>);

impl SnapshotReader {
    /// Take the newest snapshot, if one has arrived since the last take.
    pub fn take(&self) -> Option<ViewModel> {
        self.0.latest.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Call `notify` whenever a snapshot arrives in an empty slot, and once
    /// now if one is already waiting.
    pub fn on_publish(&self, notify: impl Fn() + Send + Sync + 'static) {
        let waiting = self.0.latest.lock().unwrap_or_else(|e| e.into_inner()).is_some();
        if waiting {
            notify();
        }
        *self.0.notify.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(notify));
    }
}

impl Drop for SnapshotReader {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
        *self.0.notify.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn view(revision: u64) -> ViewModel {
        ViewModel { revision, ..Default::default() }
    }

    #[test]
    fn only_the_newest_snapshot_is_kept() {
        let (tx, rx) = snapshot_slot();
        for r in 1..=100 {
            assert!(tx.publish(view(r)));
        }
        assert_eq!(rx.take().map(|v| v.revision), Some(100));
        assert!(rx.take().is_none());
    }

    #[test]
    fn the_window_is_woken_once_per_take() {
        let (tx, rx) = snapshot_slot();
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        rx.on_publish(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        tx.publish(view(1));
        tx.publish(view(2));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        rx.take();
        tx.publish(view(3));
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_closed_window_stops_the_engine() {
        let (tx, rx) = snapshot_slot();
        drop(rx);
        assert!(!tx.publish(view(1)));
    }
}
