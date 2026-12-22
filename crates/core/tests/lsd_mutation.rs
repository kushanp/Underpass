//! Mutated local service discovery announcements never panic the decoder
//! (NFR-25, PLAN-safety.md S7). Anyone on the local network can send one.

const SPECIAL: &[u8] = &[0, 0xFF, b':', b' ', b'\r', b'\n', b'*'];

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

#[test]
fn mutated_lsd_announcements_never_panic() {
    let one = underpass_core::lsd::encode(&[0xAB; 20], 6881, b"cookie").unwrap();
    let many = underpass_core::lsd::encode_many(&[[1; 20], [2; 20], [3; 20]], 51413, b"").unwrap();
    for (salt, seed) in [one, many].iter().enumerate() {
        run("lsd", seed, salt as u64, 5000, &|input| {
            let _ = underpass_core::lsd::decode(input);
        });
    }
}
