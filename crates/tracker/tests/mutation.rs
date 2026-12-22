//! Mutated tracker answers never panic their parsers (NFR-25,
//! PLAN-safety.md S7): announce and scrape bodies in every form trackers
//! send, and gzip bodies.

const SPECIAL: &[u8] = &[0, 0xFF, b':', b'e', b'i', b'l', b'd', b'9', b'-'];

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
    fn mutate(&mut self, seed: &[u8]) -> Vec<u8> {
        let mut data = seed.to_vec();
        for _ in 0..1 + self.below(4) {
            match self.below(6) {
                0 if !data.is_empty() => {
                    let i = self.below(data.len());
                    data[i] ^= 1 << self.below(8);
                }
                1 if !data.is_empty() => {
                    let i = self.below(data.len());
                    data[i] = SPECIAL[self.below(SPECIAL.len())];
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
                _ if !data.is_empty() => {
                    let at = self.below(data.len());
                    let end = (at + 1 + self.below(24)).min(data.len());
                    let span = data[at..end].to_vec();
                    data.splice(at..at, span);
                }
                _ => {}
            }
        }
        data
    }
}

/// Run `parse` on `rounds` mutations of `seed`; a panic names the input.
fn run(name: &str, seed: &[u8], salt: u64, rounds: usize, parse: &dyn Fn(&[u8])) {
    let mut m = Mutator(0x9E37_79B9_7F4A_7C15 ^ salt);
    for round in 0..rounds {
        let input = m.mutate(seed);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse(&input)));
        assert!(result.is_ok(), "{name} round {round}: {:?}", String::from_utf8_lossy(&input));
    }
}

fn bodies() -> Vec<(&'static str, Vec<u8>)> {
    let mut compact = b"d8:intervali1800e5:peers12:".to_vec();
    compact.extend_from_slice(&[1, 2, 3, 4, 0x1A, 0xE1, 5, 6, 7, 8, 0xC8, 0xD5]);
    compact.extend_from_slice(b"6:peers618:");
    compact.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0x1A, 0xE1]);
    compact.extend_from_slice(b"e");
    let mut scrape = b"d5:filesd20:".to_vec();
    scrape.extend_from_slice(&[0x42; 20]);
    scrape.extend_from_slice(b"d8:completei5e10:downloadedi9e10:incompletei2eeee");
    vec![
        ("compact", compact),
        ("dict peers", b"d8:intervali900e12:min intervali60e5:peersld2:ip7:1.2.3.47:peer id20:aaaaaaaaaaaaaaaaaaaa4:porti6881eed2:ip3:::14:porti1eeee".to_vec()),
        ("failure", b"d14:failure reason12:unregistered15:warning message4:slowe".to_vec()),
        ("scrape", scrape),
    ]
}

#[test]
fn mutated_announce_and_scrape_answers_never_panic() {
    for (salt, (name, body)) in bodies().into_iter().enumerate() {
        run(name, &body, salt as u64, 4000, &|input| {
            let _ = underpass_tracker::parse_announce(input);
            let _ = underpass_tracker::parse_scrape(input, &[0x42; 20]);
        });
    }
}

#[test]
fn mutated_gzip_bodies_never_panic() {
    // A stored block and a fixed-Huffman block ("hello hello hello").
    let stored = {
        let body = b"d8:intervali60ee";
        let mut gz = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff, 1];
        gz.extend_from_slice(&(body.len() as u16).to_le_bytes());
        gz.extend_from_slice(&(!(body.len() as u16)).to_le_bytes());
        gz.extend_from_slice(body);
        gz.extend_from_slice(&[0; 8]);
        gz
    };
    let fixed: Vec<u8> = vec![
        0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x00,
        0, 0, 0, 0, 0, 0, 0, 0,
    ];
    for (salt, (name, gz)) in [("stored", stored), ("fixed", fixed)].into_iter().enumerate() {
        run(name, &gz, 100 + salt as u64, 4000, &|input| {
            let _ = underpass_tracker::http::decompress_gzip(input, 1 << 20);
        });
    }
}
