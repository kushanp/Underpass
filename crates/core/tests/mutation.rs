//! Mutated `.torrent` files and bencode never panic the parser (NFR-25).
//!
//! A seeded loop of byte flips, truncations, inserted and removed spans and
//! edited length fields over real torrents. A panic fails the test with the
//! seed and the iteration that made the input.

use underpass_core::torrent::{parse_torrent, parse_magnet};

/// Where the length fields of an input are, as byte ranges.
type LengthFields = dyn Fn(&[u8]) -> Vec<(usize, usize)>;

/// A seeded mutator: xorshift64, so a failure names the seed that made it.
struct Mutator(u64);

impl Mutator {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    /// Apply one to four edits: byte flips and overwrites, truncation,
    /// inserted and removed spans, and edited length fields.
    fn mutate(&mut self, seed: &[u8], length_at: &LengthFields) -> Vec<u8> {
        let mut data = seed.to_vec();
        for _ in 0..1 + self.below(4) {
            match self.below(7) {
                0 if !data.is_empty() => {
                    let i = self.below(data.len());
                    data[i] ^= 1 << self.below(8);
                }
                1 if !data.is_empty() => {
                    let i = self.below(data.len());
                    data[i] = [0, 0xFF, 0x7F, 0x80, b':', b'e', b'i', b'0'][self.below(8)];
                }
                2 => {
                    let at = self.below(data.len() + 1);
                    data.truncate(at);
                }
                3 => {
                    let at = self.below(data.len() + 1);
                    let n = 1 + self.below(16);
                    let byte = self.next() as u8;
                    data.splice(at..at, std::iter::repeat_n(byte, n));
                }
                4 if !data.is_empty() => {
                    let at = self.below(data.len());
                    let end = (at + 1 + self.below(32)).min(data.len());
                    data.drain(at..end);
                }
                _ => {
                    let fields = length_at(&data);
                    if fields.is_empty() {
                        continue;
                    }
                    let (start, end) = fields[self.below(fields.len())];
                    let value = self.length_value(&data[start..end]);
                    data.splice(start..end, value);
                }
            }
        }
        data
    }

    /// A new decimal length: zero, one off, or huge.
    fn length_value(&mut self, old: &[u8]) -> Vec<u8> {
        let old: u64 = std::str::from_utf8(old).ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        let new = match self.below(5) {
            0 => 0,
            1 => old.saturating_add(1),
            2 => old.saturating_sub(1),
            3 => u64::MAX,
            _ => self.next() % 100_000,
        };
        new.to_string().into_bytes()
    }
}

/// The digits of each bencode string length (`12:`) and integer (`i42e`).
fn bencode_lengths(data: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        if data[i].is_ascii_digit() {
            let start = i;
            while i < data.len() && data[i].is_ascii_digit() {
                i += 1;
            }
            if i < data.len() && (data[i] == b':' || data[i] == b'e') {
                out.push((start, i));
            }
        } else {
            i += 1;
        }
        if out.len() > 4096 {
            break;
        }
    }
    out
}

fn seeds() -> Vec<(String, Vec<u8>)> {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut seeds = Vec::new();
    for name in ["bittorrent-v2-hybrid-test.torrent", "bittorrent-v2-test.torrent"] {
        if let Ok(raw) = std::fs::read(manifest.join("tests/fixtures").join(name)) {
            seeds.push((name.to_string(), raw));
        }
    }
    // The fixtures above are not in the repository; this one always is.
    seeds.push(("bbb.torrent".to_string(), std::fs::read(manifest.join("../../bbb.torrent")).unwrap()));
    seeds
}

#[test]
fn mutated_torrents_never_panic_the_parser() {
    // Enough to reach every branch of the parser many times over in a
    // debug build, while each seed stays a second or two.
    const ROUNDS: u64 = 3_000;
    for (index, (name, seed)) in seeds().into_iter().enumerate() {
        let mut m = Mutator(0x9E37_79B9_7F4A_7C15 ^ (index as u64 + 1));
        for round in 0..ROUNDS {
            let input = m.mutate(&seed, &bencode_lengths);
            let outcome = std::panic::catch_unwind(|| {
                let _ = parse_torrent(&input);
                let _ = underpass_core::bencode::decode(&input);
            });
            assert!(outcome.is_ok(), "{name}: round {round} panicked ({} bytes)", input.len());
        }
    }
}

#[test]
fn mutated_magnets_never_panic_the_parser() {
    let seed = b"magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Big%20Buck%20Bunny&tr=udp%3A%2F%2Fexplodie.org%3A6969&x.pe=1.2.3.4:5&xt=urn:btmh:1220d8dd32ac93357c368556af3ac1d95c9d76bd0dff6fa9833ecdac3d53134efabb";
    let mut m = Mutator(0xD1B5_4A32_D192_ED03);
    for round in 0..20_000 {
        let input = m.mutate(seed, &|_| Vec::new());
        let text = String::from_utf8_lossy(&input);
        let outcome = std::panic::catch_unwind(|| {
            let _ = parse_magnet(&text);
        });
        assert!(outcome.is_ok(), "round {round} panicked: {text}");
    }
}

#[test]
fn a_btmh_with_a_multibyte_character_is_refused_not_a_panic() {
    // Found by the loop above: the multihash prefix was split at byte 4,
    // which can fall inside a character.
    assert!(parse_magnet("magnet:?xt=urn:btmh:12\u{FFFD}20d8dd").is_err());
    assert!(parse_magnet("magnet:?xt=urn:btmh:1\u{e9}").is_err());
}
