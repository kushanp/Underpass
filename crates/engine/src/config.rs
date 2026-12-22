//! Settings every session and the listener share.
//!
//! They were process-wide statics, so two engines in one process (a test,
//! or a second client) could not differ, and nothing showed who read them.
//! The host owns one [`Config`] and hands it to every session and to the
//! listener; a change reaches connections made from then on.
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU8, Ordering};
use std::sync::Arc;
use underpass_core::EncryptionMode;

use crate::rate::SharedLimits;

#[derive(Debug)]
pub struct Config {
    encryption: AtomicU8,
    fast_extension: AtomicBool,
    listen_port: AtomicU16,
    limits: SharedLimits,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            encryption: AtomicU8::new(EncryptionMode::Preferred as u8),
            fast_extension: AtomicBool::new(true),
            listen_port: AtomicU16::new(0),
            limits: SharedLimits::default(),
        }
    }
}

impl Config {
    /// A configuration to share, with the defaults.
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// How new connections use encryption (FR-24).
    pub fn encryption(&self) -> EncryptionMode {
        match self.encryption.load(Ordering::Relaxed) {
            0 => EncryptionMode::Off,
            2 => EncryptionMode::Required,
            _ => EncryptionMode::Preferred,
        }
    }

    /// Choose how connections made from now on use encryption. Connections
    /// that are already up keep what they negotiated.
    pub fn set_encryption(&self, mode: EncryptionMode) {
        self.encryption.store(mode as u8, Ordering::Relaxed);
    }

    /// Whether new connections offer the fast extension (BEP 6).
    pub fn fast_extension(&self) -> bool {
        self.fast_extension.load(Ordering::Relaxed)
    }

    /// Offer the fast extension on connections made from now on.
    pub fn set_fast_extension(&self, on: bool) {
        self.fast_extension.store(on, Ordering::Relaxed);
    }

    /// The port peers are told to dial (FR-23). Zero until the host sets it.
    pub fn listen_port(&self) -> u16 {
        self.listen_port.load(Ordering::Relaxed)
    }

    pub fn set_listen_port(&self, port: u16) {
        self.listen_port.store(port, Ordering::Relaxed);
    }

    /// The rate limits every torrent draws on as well as its own (FR-9).
    pub fn limits(&self) -> &SharedLimits {
        &self.limits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_per_config() {
        let a = Config::shared();
        let b = Config::shared();
        a.set_encryption(EncryptionMode::Required);
        a.set_fast_extension(false);
        a.set_listen_port(6881);
        assert_eq!(a.encryption(), EncryptionMode::Required);
        assert!(!a.fast_extension());
        assert_eq!(a.listen_port(), 6881);
        assert_eq!(b.encryption(), EncryptionMode::Preferred);
        assert!(b.fast_extension());
        assert_eq!(b.listen_port(), 0);
    }
}
