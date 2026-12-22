//! RPC authentication: a per-user secret token (FR-58, NFR-31).
//!
//! The token is 32 bytes of random data, shown once and stored only as a hash.
//! Every comparison is constant time, so a caller cannot learn the token by
//! timing repeated guesses. It is never logged.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use std::sync::Mutex;

/// The length of the raw secret, in bytes (NFR-31: at least 32).
pub const TOKEN_BYTES: usize = 32;
/// The token's printable form: hex, so it can be pasted into a header.
pub const TOKEN_CHARS: usize = TOKEN_BYTES * 2;
/// Requests per second allowed per token (FR-59).
pub const RATE_LIMIT_PER_SECOND: u32 = 20;

/// A generated secret and its stored hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Secret {
    /// The hex form the user copies into a request header. It is held only
    /// while the settings dialog is open.
    plaintext: String,
    /// The stored form: a hash of the plaintext, so a stolen database does
    /// not yield a working token.
    stored: Vec<u8>,
}

impl Secret {
    /// Generate a fresh 32-byte secret from the OS entropy source.
    ///
    /// `None` when the OS cannot supply random bytes: a token made from
    /// anything weaker (the clock, an address) could be guessed, so there is
    /// no token rather than a weak one.
    pub fn generate() -> Option<Self> {
        Self::generate_from(|out| getrandom::getrandom(out).is_ok())
    }

    /// Generate a secret from `fill`, which returns whether it filled the
    /// buffer.
    fn generate_from(fill: impl FnOnce(&mut [u8]) -> bool) -> Option<Self> {
        let mut raw = [0u8; TOKEN_BYTES];
        if !fill(&mut raw) {
            return None;
        }
        let plaintext = to_hex(&raw);
        let stored = hash_hex(&plaintext).to_vec();
        Some(Self {
            plaintext,
            stored,
        })
    }

    /// Rebuild a secret from a plaintext the user supplied, so a token can be
    /// restored from a backup.
    pub fn from_plaintext(plaintext: &str) -> Option<Self> {
        let trimmed = plaintext.trim();
        if trimmed.len() != TOKEN_CHARS {
            return None;
        }
        if !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self {
            plaintext: trimmed.to_ascii_lowercase(),
            stored: hash_hex(trimmed).to_vec(),
        })
    }

    /// Rebuild a secret from its stored hash, as hex (FR-58). The plaintext
    /// is not recoverable from it, so [`plaintext`](Self::plaintext) is empty:
    /// the token was shown once, when it was made.
    pub fn from_stored_hex(stored: &str) -> Option<Self> {
        let stored = stored.trim();
        if stored.len() != 64 || !stored.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let bytes = (0..32)
            .map(|i| u8::from_str_radix(&stored[i * 2..i * 2 + 2], 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        Some(Self {
            plaintext: String::new(),
            stored: bytes,
        })
    }

    /// The stored hash as hex, for the settings table.
    pub fn stored_hex(&self) -> String {
        to_hex(&self.stored)
    }

    /// The token to hand to the user. Only meaningful before it is stored;
    /// it is never written to the log (NFR-31).
    pub fn plaintext(&self) -> &str {
        &self.plaintext
    }

    /// The stored hash, for the database.
    pub fn stored(&self) -> &[u8] {
        &self.stored
    }

    /// Check a presented token in constant time.
    pub fn verify(&self, presented: &str) -> bool {
        let presented = presented.trim();
        // A wrong length is rejected without hashing, so the work does not
        // depend on the guess.
        if presented.len() != TOKEN_CHARS {
            return false;
        }
        if !presented.chars().all(|c| c.is_ascii_hexdigit()) {
            return false;
        }
        // Hex is case-insensitive, so both sides are lower-cased before
        // hashing. A user pasting a token from a settings dialog should not
        // fail because their terminal upper-cased it.
        let candidate = hash_hex(&presented.to_ascii_lowercase());
        constant_time_eq(&candidate, &self.stored)
    }
}

/// Hash a hex token for storage. SHA-256 is the storage hash: the input is
/// already 32 bytes of entropy, so this is about not storing the secret
/// itself rather than about password strength.
pub fn hash_hex(token: &str) -> [u8; 32] {
    let mut h = <sha2::Sha256 as sha2::Digest>::new();
    sha2::Digest::update(&mut h, token.as_bytes());
    <sha2::Sha256 as sha2::Digest>::finalize(h).into()
}

/// Compare two byte strings without an early exit, so the time taken does not
/// depend on where they first differ (NFR-31).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn to_hex(raw: &[u8]) -> String {
    let mut s = String::with_capacity(raw.len() * 2);
    for b in raw {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}


/// A per-token rate limiter (FR-59).
///
/// A sliding one-second window: at most `RATE_LIMIT_PER_SECOND` requests are
/// allowed, and the count resets each second. It is deliberately simple, since
/// the only caller is a loopback socket with one token.
pub struct RateLimiter {
    window_start: Mutex<Instant>,
    count: AtomicU64,
    /// Requests refused since start, for the status surface.
    refused: AtomicU64,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self {
            window_start: Mutex::new(Instant::now()),
            count: AtomicU64::new(0),
            refused: AtomicU64::new(0),
        }
    }

    /// Take one token from the budget, or refuse.
    pub fn allow(&self) -> bool {
        let now = Instant::now();
        let mut start = self.window_start.lock().expect("the rate limiter lock");
        if now.duration_since(*start) >= std::time::Duration::from_secs(1) {
            *start = now;
            self.count.store(0, Ordering::Relaxed);
        }
        let used = self.count.fetch_add(1, Ordering::Relaxed);
        if used >= u64::from(RATE_LIMIT_PER_SECOND) {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// How many requests have been refused since start.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_token_is_made_when_the_random_source_fails() {
        // No weak fallback: a failed OS generator means no token at all.
        assert!(Secret::generate_from(|_| false).is_none());
        let made = Secret::generate_from(|out| {
            out.fill(7);
            true
        })
        .expect("a filled buffer makes a token");
        assert_eq!(made.plaintext(), "07".repeat(TOKEN_BYTES));
    }

    #[test]
    fn a_generated_secret_has_the_required_length() {
        let s = Secret::generate().expect("OS random source");
        // NFR-31: at least 32 bytes, presented as hex.
        assert_eq!(s.plaintext().len(), TOKEN_CHARS);
        assert_eq!(TOKEN_BYTES, 32);
        assert!(s.plaintext().chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn two_generated_secrets_differ() {
        let a = Secret::generate().expect("OS random source");
        let b = Secret::generate().expect("OS random source");
        assert_ne!(a.plaintext(), b.plaintext());
    }

    #[test]
    fn the_correct_token_verifies() {
        let s = Secret::generate().expect("OS random source");
        assert!(s.verify(s.plaintext()));
    }

    #[test]
    fn a_wrong_token_is_refused() {
        let s = Secret::generate().expect("OS random source");
        assert!(!s.verify("0000000000000000000000000000000000000000000000000000000000000000"));
        assert!(!s.verify(""));
        assert!(!s.verify("short"));
        assert!(!s.verify(&"z".repeat(TOKEN_CHARS)));
    }

    #[test]
    fn the_stored_form_is_not_the_plaintext() {
        let s = Secret::generate().expect("OS random source");
        assert_ne!(s.stored(), s.plaintext().as_bytes());
        // The stored form is the hash, and verifying recomputes it.
        assert_eq!(s.stored(), hash_hex(s.plaintext()).as_slice());
    }

    #[test]
    fn a_secret_can_be_restored_from_its_plaintext() {
        let original = Secret::generate().expect("OS random source");
        let restored = Secret::from_plaintext(original.plaintext()).unwrap();
        assert!(restored.verify(original.plaintext()));
        assert_eq!(restored.stored(), original.stored());
    }

    #[test]
    fn a_malformed_token_is_not_restored() {
        assert!(Secret::from_plaintext("too short").is_none());
        assert!(Secret::from_plaintext(&"g".repeat(TOKEN_CHARS)).is_none());
        assert!(Secret::from_plaintext("").is_none());
    }

    #[test]
    fn verification_is_case_insensitive_on_hex() {
        let s = Secret::generate().expect("OS random source");
        let upper = s.plaintext().to_ascii_uppercase();
        assert!(s.verify(&upper), "hex case does not change the token");
    }

    #[test]
    fn constant_time_eq_behaves_like_eq() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn the_rate_limiter_allows_the_budget_then_refuses() {
        let rl = RateLimiter::new();
        for i in 0..RATE_LIMIT_PER_SECOND {
            assert!(rl.allow(), "request {i} is within the budget");
        }
        assert!(!rl.allow(), "the 21st request in a second is refused");
        assert_eq!(rl.refused(), 1);
    }

    #[test]
    fn the_rate_limiter_resets_after_a_second() {
        let rl = RateLimiter::new();
        for _ in 0..RATE_LIMIT_PER_SECOND + 5 {
            let _ = rl.allow();
        }
        assert!(!rl.allow());
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(rl.allow(), "the budget refills after a second");
    }

    #[test]
    fn a_rate_limiter_is_usable_from_several_threads() {
        let rl = std::sync::Arc::new(RateLimiter::new());
        let mut handles = Vec::new();
        for _ in 0..4 {
            let rl = std::sync::Arc::clone(&rl);
            handles.push(std::thread::spawn(move || {
                (0..10).filter(|_| rl.allow()).count()
            }));
        }
        let allowed: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert!(
            allowed <= RATE_LIMIT_PER_SECOND as usize + 4,
            "the budget is shared, not per thread: {allowed}"
        );
    }
}

#[cfg(test)]
mod stored_tests {
    use super::*;

    #[test]
    fn a_secret_rebuilt_from_its_stored_hash_still_verifies() {
        let made = Secret::generate().expect("OS random source");
        let kept = Secret::from_stored_hex(&made.stored_hex()).expect("valid hex");
        assert!(kept.verify(made.plaintext()));
        assert!(!kept.verify(&"0".repeat(TOKEN_CHARS)));
        assert!(kept.plaintext().is_empty(), "the plaintext is not kept");
        assert!(Secret::from_stored_hex("not hex").is_none());
    }
}
