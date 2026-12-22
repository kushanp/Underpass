//! The building blocks of Message Stream Encryption, the BitTorrent protocol
//! encryption that every mainstream client speaks.
//!
//! MSE wraps a peer connection before the BEP 3 handshake: the two sides do a
//! Diffie-Hellman key exchange, prove they know the torrent's info hash, and
//! then either RC4-encrypt everything that follows or carry on in the clear
//! behind the obfuscated opening. It hides the protocol from traffic shaping
//! and lets this client talk to peers that refuse plain connections. It is
//! obfuscation, not strong security: RC4 and a 768-bit group are what the
//! protocol fixes, and nothing authenticates the other side.
//!
//! This module holds the parts with no I/O in them: the key exchange, the
//! hashes that name the torrent, and the stream cipher. The exchange itself is
//! driven from the engine's network thread.

use num_bigint::BigUint;
use underpass_hash::Sha1Hasher;

/// The length of a Diffie-Hellman public key and of the shared secret.
pub const KEY_LEN: usize = 96;
/// The most random padding either side may add to hide message lengths.
pub const MAX_PAD: usize = 512;
/// The verification constant: eight zero bytes, sent encrypted, which is how
/// each side finds where the other's encrypted stream starts.
pub const VC: [u8; 8] = [0; 8];
/// `crypto_provide` / `crypto_select` bit: the rest of the stream is plain.
pub const CRYPTO_PLAINTEXT: u32 = 1;
/// `crypto_provide` / `crypto_select` bit: the rest of the stream is RC4.
pub const CRYPTO_RC4: u32 = 2;

/// The 768-bit prime the protocol fixes. The generator is 2.
const PRIME_HEX: &[u8] = b"FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1\
29024E088A67CC74020BBEA63B139B22514A08798E3404DD\
EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245\
E485B576625E7EC6F44C42E9A63A36210000000000090563";
/// RC4 output thrown away before use, which the protocol requires because the
/// start of an RC4 stream leaks key material.
const RC4_DISCARD: usize = 1024;

fn prime() -> BigUint {
    BigUint::parse_bytes(PRIME_HEX, 16).expect("the prime is valid hex")
}

/// Fill `buf` from the operating system's random source.
pub fn random_bytes(buf: &mut [u8]) {
    if getrandom::getrandom(buf).is_err() {
        // No system randomness is not expected on any supported platform. The
        // hasher's per-process keys still give values an observer cannot
        // predict, which is all the padding and the obfuscation key need.
        use std::hash::{BuildHasher, RandomState};
        for (i, chunk) in buf.chunks_mut(8).enumerate() {
            let word = RandomState::new().hash_one(i).to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

/// Random padding of a random length up to [`MAX_PAD`].
pub fn random_pad() -> Vec<u8> {
    let mut len = [0u8; 2];
    random_bytes(&mut len);
    let mut pad = vec![0u8; u16::from_le_bytes(len) as usize % (MAX_PAD + 1)];
    random_bytes(&mut pad);
    pad
}

/// One side of the Diffie-Hellman exchange.
pub struct KeyExchange {
    private: BigUint,
    public: [u8; KEY_LEN],
}

impl KeyExchange {
    /// A fresh key pair. The private key is 160 random bits, which is what
    /// the protocol recommends.
    pub fn new() -> Self {
        let mut private = [0u8; 20];
        random_bytes(&mut private);
        Self::from_private(&private)
    }

    /// The key pair for a given private key, so tests are repeatable.
    pub fn from_private(private: &[u8]) -> Self {
        let private = BigUint::from_bytes_be(private);
        let public = BigUint::from(2u8).modpow(&private, &prime());
        Self {
            private,
            public: to_key(&public),
        }
    }

    /// The public key to send, big-endian and padded to [`KEY_LEN`].
    pub fn public(&self) -> &[u8; KEY_LEN] {
        &self.public
    }

    /// The shared secret, given the other side's public key.
    ///
    /// `None` for a key that would make the secret predictable (0, 1, or
    /// p - 1) or that is out of range: a peer sending one is not doing a real
    /// exchange.
    pub fn secret(&self, their_public: &[u8]) -> Option<[u8; KEY_LEN]> {
        if their_public.len() != KEY_LEN {
            return None;
        }
        let p = prime();
        let theirs = BigUint::from_bytes_be(their_public);
        let one = BigUint::from(1u8);
        if theirs <= one || theirs >= &p - &one {
            return None;
        }
        Some(to_key(&theirs.modpow(&self.private, &p)))
    }
}

impl Default for KeyExchange {
    fn default() -> Self {
        Self::new()
    }
}

/// A number below the prime as [`KEY_LEN`] big-endian bytes.
fn to_key(n: &BigUint) -> [u8; KEY_LEN] {
    let bytes = n.to_bytes_be();
    let mut out = [0u8; KEY_LEN];
    out[KEY_LEN - bytes.len()..].copy_from_slice(&bytes);
    out
}

fn hash(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = Sha1Hasher::new();
    for part in parts {
        h.update(part);
    }
    h.finish()
}

/// `HASH('req1', S)`: what the initiator sends after its padding, and what
/// the receiver looks for to find the end of that padding.
pub fn req1(secret: &[u8; KEY_LEN]) -> [u8; 20] {
    hash(&[b"req1", secret])
}

/// `HASH('req2', SKEY) xor HASH('req3', S)`: names the torrent to a receiver
/// that already has it, without showing the info hash to anyone else.
pub fn torrent_proof(secret: &[u8; KEY_LEN], info_hash: &[u8; 20]) -> [u8; 20] {
    let mut out = hash(&[b"req2", info_hash]);
    for (o, m) in out.iter_mut().zip(hash(&[b"req3", secret])) {
        *o ^= m;
    }
    out
}

/// The RC4 state for one direction of a connection.
#[derive(Clone)]
pub struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    /// A cipher keyed with `key`, positioned at the very start of its stream.
    pub fn new(key: &[u8]) -> Self {
        let mut s = [0u8; 256];
        for (i, slot) in s.iter_mut().enumerate() {
            *slot = i as u8;
        }
        let mut j = 0u8;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, j as usize);
        }
        Self { s, i: 0, j: 0 }
    }

    /// Encrypt or decrypt `data` in place; the operation is the same.
    pub fn apply(&mut self, data: &mut [u8]) {
        for byte in data {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.s[self.i as usize]);
            self.s.swap(self.i as usize, self.j as usize);
            let k = self.s[self.i as usize].wrapping_add(self.s[self.j as usize]);
            *byte ^= self.s[k as usize];
        }
    }
}

/// Both directions of an encrypted connection.
#[derive(Clone)]
pub struct Cipher {
    /// Applied to everything this side sends.
    pub enc: Rc4,
    /// Applied to everything this side receives.
    pub dec: Rc4,
}

impl Cipher {
    /// The ciphers for one side of an exchange that produced `secret` for the
    /// torrent `info_hash`. The initiator sends with key A and receives with
    /// key B; the receiver does the opposite.
    pub fn new(secret: &[u8; KEY_LEN], info_hash: &[u8; 20], initiator: bool) -> Self {
        let stream = |label: &[u8]| {
            let mut rc4 = Rc4::new(&hash(&[label, secret, info_hash]));
            rc4.apply(&mut [0u8; RC4_DISCARD]);
            rc4
        };
        let (a, b) = (stream(b"keyA"), stream(b"keyB"));
        if initiator {
            Self { enc: a, dec: b }
        } else {
            Self { enc: b, dec: a }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc4_matches_the_published_test_vector() {
        let mut data = *b"Plaintext";
        Rc4::new(b"Key").apply(&mut data);
        assert_eq!(data, [0xBB, 0xF3, 0x16, 0xE8, 0xD9, 0x40, 0xAF, 0x0A, 0xD3]);

        let mut data = *b"Attack at dawn";
        Rc4::new(b"Secret").apply(&mut data);
        assert_eq!(
            data,
            [0x45, 0xA0, 0x1F, 0x64, 0x5F, 0xC3, 0x5B, 0x38, 0x35, 0x52, 0x54, 0x4B, 0x9B, 0xF5]
        );
    }

    #[test]
    fn rc4_keeps_its_place_across_calls() {
        let mut whole = [7u8; 100];
        Rc4::new(b"k").apply(&mut whole);
        let mut parts = [7u8; 100];
        let mut rc4 = Rc4::new(b"k");
        let (a, b) = parts.split_at_mut(33);
        rc4.apply(a);
        rc4.apply(b);
        assert_eq!(whole, parts);
    }

    #[test]
    fn both_sides_reach_the_same_secret() {
        let a = KeyExchange::new();
        let b = KeyExchange::new();
        let sa = a.secret(b.public()).expect("a valid key");
        let sb = b.secret(a.public()).expect("a valid key");
        assert_eq!(sa, sb);
        assert_ne!(a.public(), b.public());
    }

    #[test]
    fn the_public_key_is_two_to_the_private_key() {
        // 2^1 and 2^10 are below the prime, so they come back unreduced.
        assert_eq!(KeyExchange::from_private(&[1]).public()[KEY_LEN - 1], 2);
        let k = KeyExchange::from_private(&[10]);
        assert_eq!(&k.public()[KEY_LEN - 2..], &[4, 0]);
        assert!(k.public()[..KEY_LEN - 2].iter().all(|&b| b == 0));
    }

    #[test]
    fn a_degenerate_public_key_is_refused() {
        let k = KeyExchange::new();
        let mut key = [0u8; KEY_LEN];
        assert!(k.secret(&key).is_none(), "zero");
        key[KEY_LEN - 1] = 1;
        assert!(k.secret(&key).is_none(), "one");
        assert!(k.secret(&[0xFF; KEY_LEN]).is_none(), "above the prime");
        let p_minus_one = to_key(&(prime() - BigUint::from(1u8)));
        assert!(k.secret(&p_minus_one).is_none(), "p - 1");
        assert!(k.secret(&[2; 10]).is_none(), "the wrong length");
    }

    #[test]
    fn each_side_decrypts_what_the_other_encrypts() {
        let secret = [0x5A; KEY_LEN];
        let info_hash = [0x11; 20];
        let mut a = Cipher::new(&secret, &info_hash, true);
        let mut b = Cipher::new(&secret, &info_hash, false);
        let mut data = *b"from the initiator";
        a.enc.apply(&mut data);
        assert_ne!(&data, b"from the initiator");
        b.dec.apply(&mut data);
        assert_eq!(&data, b"from the initiator");
        let mut data = *b"from the receiver";
        b.enc.apply(&mut data);
        a.dec.apply(&mut data);
        assert_eq!(&data, b"from the receiver");
    }

    #[test]
    fn the_torrent_proof_depends_on_the_info_hash() {
        let secret = [3u8; KEY_LEN];
        assert_ne!(torrent_proof(&secret, &[1; 20]), torrent_proof(&secret, &[2; 20]));
        assert_ne!(req1(&secret), req1(&[4u8; KEY_LEN]));
    }

    #[test]
    fn padding_stays_within_the_limit() {
        for _ in 0..50 {
            assert!(random_pad().len() <= MAX_PAD);
        }
    }
}
