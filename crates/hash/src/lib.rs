//! Piece and metadata hashing (FR-7, FR-29, NFR-17, NFR-18).
//!
//! SHA-1 for v1 pieces and the BEP 52 SHA-256 Merkle tree, with a runtime
//! report of which path is in use. The RustCrypto backends already dispatch
//! to SHA-NI and AVX2 where the CPU supports them, so this crate measures and
//! reports rather than hand-rolling assembly.
#![forbid(unsafe_code)]

use sha1::Digest as _;

/// Which hardware path the SHA-1 implementation is using (NFR-18).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashPath {
    /// SHA-NI instructions.
    ShaNi,
    /// AVX2 vectorised.
    Avx2,
    /// Generic software fallback.
    Software,
}

impl HashPath {
    pub fn as_str(self) -> &'static str {
        match self {
            HashPath::ShaNi => "sha-ni",
            HashPath::Avx2 => "avx2",
            HashPath::Software => "software",
        }
    }
}

/// Detect the SHA-1 acceleration path this CPU offers (NFR-18).
pub fn detect_sha1_path() -> HashPath {
    if std::arch::is_x86_feature_detected!("sha") {
        HashPath::ShaNi
    } else if std::arch::is_x86_feature_detected!("avx2") {
        HashPath::Avx2
    } else {
        HashPath::Software
    }
}

/// Detect SHA-256 acceleration. SHA-256 hardware instructions (SHA-NI part 2)
/// are not universally available, so this reports the wider vector path.
pub fn detect_sha256_path() -> HashPath {
    if std::arch::is_x86_feature_detected!("avx2") {
        HashPath::Avx2
    } else {
        HashPath::Software
    }
}

/// Incremental SHA-1, so a piece can be hashed as its blocks arrive.
#[derive(Clone, Default)]
pub struct Sha1Hasher {
    inner: sha1::Sha1,
}

impl Sha1Hasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub fn finish(self) -> [u8; 20] {
        self.inner.finalize().into()
    }
}

/// Incremental SHA-256.
#[derive(Clone, Default)]
pub struct Sha256Hasher {
    inner: sha2::Sha256,
}

impl Sha256Hasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub fn finish(self) -> [u8; 32] {
        self.inner.finalize().into()
    }
}

/// Hash a complete v1 piece (BEP 3): SHA-1 of the raw piece bytes.
pub fn hash_piece_v1(data: &[u8]) -> [u8; 20] {
    let mut h = sha1::Sha1::new();
    h.update(data);
    h.finalize().into()
}

/// BEP 52 leaf size: SHA-256 is taken over each 16 KiB block of a file.
pub const BLOCK_SIZE: usize = 16 * 1024;

/// A hash beyond the end of a file in a BEP 52 tree: 32 zero bytes.
const ZERO: [u8; 32] = [0; 32];

fn sha256_pair(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = sha2::Sha256::new();
    h.update(left);
    h.update(right);
    h.finalize().into()
}

/// The SHA-256 of each 16 KiB block of `data`, the leaves of a BEP 52 tree.
/// The final block is hashed as it is, shorter, not padded.
pub fn block_hashes(data: &[u8]) -> Vec<[u8; 32]> {
    data.chunks(BLOCK_SIZE)
        .map(|block| sha2::Sha256::digest(block).into())
        .collect()
}

/// The root of a subtree of `2^levels` leaves that all lie past the end of a
/// file: zero leaves, hashed up `levels` times (BEP 52). It pads a piece
/// layer, where each missing piece stands for a whole subtree of zero leaves.
pub fn pad_hash(levels: u32) -> [u8; 32] {
    (0..levels).fold(ZERO, |h, _| sha256_pair(&h, &h))
}

/// The root of a BEP 52 Merkle tree over `nodes`, padded with `pad` to the
/// next power of two. Odd nodes are never duplicated: the tree is full, and
/// what lies past the end of the file is `pad`. One node is its own root;
/// none gives `pad`.
pub fn merkle_root(nodes: &[[u8; 32]], pad: [u8; 32]) -> [u8; 32] {
    let width = nodes.len().max(1).next_power_of_two();
    let mut level: Vec<[u8; 32]> = nodes.to_vec();
    level.resize(width, pad);
    while level.len() > 1 {
        level = level.chunks(2).map(|pair| sha256_pair(&pair[0], &pair[1])).collect();
    }
    level[0]
}

/// How many tree levels one piece spans: log2 of its 16 KiB blocks. A BEP 52
/// piece length is a power of two of at least 16 KiB, so this is exact.
pub fn piece_levels(piece_length: u32) -> u32 {
    (piece_length as usize / BLOCK_SIZE).max(1).trailing_zeros()
}

/// A file's `pieces root` from its piece layer: the layer's hashes are the
/// tree's nodes one piece up from the leaves, padded with the root of a
/// piece of zero leaves (BEP 52).
pub fn root_from_layer(piece_length: u32, layer: &[[u8; 32]]) -> [u8; 32] {
    merkle_root(layer, pad_hash(piece_levels(piece_length)))
}

/// The hash one piece of a file contributes to its piece layer: the root of
/// the piece's blocks, padded with zero leaves to the piece's full width,
/// so a file's last, short piece still covers a whole subtree (BEP 52).
pub fn piece_layer_hash(piece_length: u32, data: &[u8]) -> [u8; 32] {
    let mut leaves = block_hashes(data);
    leaves.resize(1usize << piece_levels(piece_length), ZERO);
    merkle_root(&leaves, ZERO)
}

/// A file's `pieces root` from its whole contents. For a file of one piece
/// or less there is no piece layer; this is the root it is checked against.
pub fn file_root(data: &[u8]) -> [u8; 32] {
    merkle_root(&block_hashes(data), ZERO)
}

/// A file's Merkle tree from its piece layer up to its root (BEP 52), kept
/// to answer hash requests without rebuilding it for each one.
#[derive(Debug, Clone)]
pub struct LayerTree {
    /// `levels[0]` is the piece layer padded to a power of two; the last
    /// level holds the root alone.
    levels: Vec<Vec<[u8; 32]>>,
    /// The piece layer's number above the 16 KiB leaves.
    base_layer: u32,
}

impl LayerTree {
    pub fn new(piece_length: u32, layer: &[[u8; 32]]) -> Self {
        let base_layer = piece_levels(piece_length);
        let mut level = layer.to_vec();
        level.resize(layer.len().max(1).next_power_of_two(), pad_hash(base_layer));
        let mut levels = vec![level];
        while levels.last().is_some_and(|l| l.len() > 1) {
            let next = levels.last().unwrap().chunks(2).map(|p| sha256_pair(&p[0], &p[1])).collect();
            levels.push(next);
        }
        Self { levels, base_layer }
    }

    pub fn root(&self) -> [u8; 32] {
        self.levels.last().map_or(ZERO, |l| l[0])
    }

    /// The piece layer's number, as a hash request names it.
    pub fn base_layer(&self) -> u32 {
        self.base_layer
    }

    /// The answer to a request for `length` hashes of the piece layer from
    /// `index`, with `proof_layers` of proof: the hashes, then one uncle per
    /// proof layer above the span, lowest first. BEP 52 leaves out the first
    /// `log2(length) - 1` proof layers, whose uncles the span itself holds,
    /// and there is no uncle above the root. `None` for a span BEP 52 does
    /// not allow or that lies past the tree.
    pub fn answer(&self, index: u32, length: u32, proof_layers: u32) -> Option<Vec<[u8; 32]>> {
        if length < 2 || !length.is_power_of_two() || !index.is_multiple_of(length) {
            return None;
        }
        let base = &self.levels[0];
        let (start, end) = (index as usize, index as usize + length as usize);
        if end > base.len() {
            return None;
        }
        let mut out = base[start..end].to_vec();
        let span_height = length.trailing_zeros();
        for k in span_height..=proof_layers {
            let Some(level) = self.levels.get(k as usize) else { break };
            if level.len() < 2 {
                break;
            }
            out.push(level[(start >> k) ^ 1]);
        }
        Some(out)
    }
}

/// The outcome of checking a piece against its hashes (FR-7, NFR-23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceVerdict {
    /// The piece matches its hash.
    Valid,
    /// It does not, or there is no hash to check it against.
    Invalid,
    /// A hybrid's piece that matches its v1 hash but not its v2 tree: the
    /// data is what the v1 half describes, and the two halves disagree (FR-3).
    Unreconcilable,
}

/// What one piece's v2 data must hash to (BEP 52).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2Piece {
    /// The piece-layer hash, or, for a file of one piece or less, the
    /// file's `pieces root`.
    pub root: [u8; 32],
    /// True when `root` is the file's root rather than a layer hash.
    pub whole_file: bool,
    /// How many of the piece's bytes are the file's: the rest of a hybrid's
    /// piece is pad zeros, which v2 does not hash.
    pub length: u32,
}

impl V2Piece {
    /// Whether `data`, of which the first `length` bytes count, hashes to
    /// `root` in a torrent of `piece_length`.
    pub fn matches(&self, piece_length: u32, data: &[u8]) -> bool {
        let Some(data) = data.get(..self.length as usize) else {
            return false;
        };
        let got = if self.whole_file { file_root(data) } else { piece_layer_hash(piece_length, data) };
        got == self.root
    }
}

/// Every piece's hashes: v1 (SHA-1 per piece) and v2 (BEP 52 Merkle), either
/// of which may be empty. A v2 entry is `None` for a piece no file's data
/// reaches (a hybrid pad file a piece long or more). Shared, so a clone is
/// cheap.
#[derive(Debug, Clone)]
pub struct PieceHashes {
    pub piece_length: u32,
    pub v1: std::sync::Arc<[[u8; 20]]>,
    pub v2: std::sync::Arc<[Option<V2Piece>]>,
}

impl Default for PieceHashes {
    fn default() -> Self {
        Self::v1_only(BLOCK_SIZE as u32, Vec::new())
    }
}

impl PieceHashes {
    pub fn new(piece_length: u32, v1: Vec<[u8; 20]>, v2: Vec<Option<V2Piece>>) -> Self {
        Self { piece_length, v1: v1.into(), v2: v2.into() }
    }
    pub fn v1_only(piece_length: u32, v1: Vec<[u8; 20]>) -> Self {
        Self::new(piece_length, v1, Vec::new())
    }
    /// Check piece `index`'s `data` against every hash the torrent has.
    pub fn check(&self, index: u32, data: &[u8]) -> PieceVerdict {
        let v2 = self.v2.get(index as usize).and_then(Option::as_ref);
        check_piece(self.piece_length, data, self.v1.get(index as usize), v2)
    }
}

/// Check a piece against its v1 hash, its v2 hash, or both. With neither
/// the piece cannot be trusted, and is invalid.
pub fn check_piece(piece_length: u32, data: &[u8], v1: Option<&[u8; 20]>, v2: Option<&V2Piece>) -> PieceVerdict {
    match (v1, v2) {
        (Some(v1), v2) => {
            if &hash_piece_v1(data) != v1 {
                PieceVerdict::Invalid
            } else if v2.is_some_and(|v2| !v2.matches(piece_length, data)) {
                PieceVerdict::Unreconcilable
            } else {
                PieceVerdict::Valid
            }
        }
        (None, Some(v2)) if v2.matches(piece_length, data) => PieceVerdict::Valid,
        _ => PieceVerdict::Invalid,
    }
}

/// Verify one piece against its v1 hash alone; [`check_piece`] checks v2 too.
pub fn verify_piece(data: &[u8], v1_hash: Option<&[u8; 20]>) -> PieceVerdict {
    match v1_hash {
        Some(h) if &hash_piece_v1(data) == h => PieceVerdict::Valid,
        _ => PieceVerdict::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layer_tree_answers_with_hashes_then_uncles() {
        let pl = 32 * 1024;
        let layer: Vec<[u8; 32]> = (0..5u8).map(|i| [i; 32]).collect();
        let tree = LayerTree::new(pl, &layer);
        assert_eq!(tree.root(), root_from_layer(pl, &layer));
        assert_eq!(tree.base_layer(), 1);
        // Two hashes from index 2 with no proof: just them.
        assert_eq!(tree.answer(2, 2, 0).unwrap(), vec![[2; 32], [3; 32]]);
        // With proof up to the root: the pair (0,1)'s parent is the uncle at
        // height 1, then the right half's parent at height 2.
        let pad = pad_hash(1);
        let h = |a: &[u8; 32], b: &[u8; 32]| sha256_pair(a, b);
        let left = h(&[0; 32], &[1; 32]);
        let right = h(&h(&[4; 32], &pad), &h(&pad, &pad));
        assert_eq!(tree.answer(2, 2, 8).unwrap(), vec![[2; 32], [3; 32], left, right]);
        // Past the padded width, a ragged span or a single hash is refused.
        assert!(tree.answer(8, 2, 0).is_none());
        assert!(tree.answer(1, 2, 0).is_none());
        assert!(tree.answer(0, 1, 0).is_none());
        // The padding past the file's last piece is served as part of the tree.
        assert_eq!(tree.answer(4, 4, 0).unwrap(), vec![[4; 32], pad, pad, pad]);
    }

    fn data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 300) as u8).collect()
    }

    #[test]
    fn a_v2_piece_checks_against_its_layer_hash() {
        let piece_length = 64 * 1024;
        let file = data(150_000);
        let piece = &file[64 * 1024..128 * 1024];
        let v2 = V2Piece { root: piece_layer_hash(piece_length, piece), whole_file: false, length: piece.len() as u32 };
        assert_eq!(check_piece(piece_length, piece, None, Some(&v2)), PieceVerdict::Valid);
        let mut bad = piece.to_vec();
        bad[100] ^= 1;
        assert_eq!(check_piece(piece_length, &bad, None, Some(&v2)), PieceVerdict::Invalid);
    }

    #[test]
    fn a_one_piece_file_checks_against_its_root() {
        let file = data(40_000);
        let v2 = V2Piece { root: file_root(&file), whole_file: true, length: 40_000 };
        assert_eq!(check_piece(64 * 1024, &file, None, Some(&v2)), PieceVerdict::Valid);
        // A hybrid's piece carries pad zeros past the file; v2 ignores them.
        let mut padded = file.clone();
        padded.resize(64 * 1024, 0);
        assert_eq!(check_piece(64 * 1024, &padded, Some(&hash_piece_v1(&padded)), Some(&v2)), PieceVerdict::Valid);
    }

    #[test]
    fn v1_matching_but_v2_not_is_unreconcilable() {
        let file = data(40_000);
        let wrong = V2Piece { root: [9; 32], whole_file: true, length: 40_000 };
        let v1 = hash_piece_v1(&file);
        assert_eq!(check_piece(64 * 1024, &file, Some(&v1), Some(&wrong)), PieceVerdict::Unreconcilable);
        assert_eq!(check_piece(64 * 1024, &file, Some(&[0; 20]), Some(&wrong)), PieceVerdict::Invalid);
        assert_eq!(check_piece(64 * 1024, &file, None, None), PieceVerdict::Invalid, "no hash, no trust");
    }

    #[test]
    fn sha1_matches_known_vectors() {
        // RFC 3174 test vectors.
        assert_eq!(
            hash_piece_v1(b"abc"),
            [
                0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78,
                0x50, 0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d
            ]
        );
        assert_eq!(
            hash_piece_v1(b""),
            [
                0xda, 0x39, 0xa3, 0xee, 0x5e, 0x6b, 0x4b, 0x0d, 0x32, 0x55, 0xbf, 0xef, 0x95,
                0x60, 0x18, 0x90, 0xaf, 0xd8, 0x07, 0x09
            ]
        );
    }

    #[test]
    fn incremental_sha1_matches_oneshot() {
        let data: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
        let mut h = Sha1Hasher::new();
        for chunk in data.chunks(1024) {
            h.update(chunk);
        }
        assert_eq!(h.finish(), hash_piece_v1(&data));
    }

    #[test]
    fn sha256_matches_known_vector() {
        let mut h = Sha256Hasher::new();
        h.update(b"abc");
        assert_eq!(
            h.finish(),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad
            ]
        );
    }

    fn sha(data: &[u8]) -> [u8; 32] {
        sha2::Sha256::digest(data).into()
    }

    #[test]
    fn one_block_is_its_own_root() {
        let data = vec![9u8; 4096];
        assert_eq!(file_root(&data), sha(&data), "a short block is hashed unpadded");
    }

    #[test]
    fn a_tree_is_padded_with_zero_hashes_not_duplicates() {
        let data = vec![7u8; 3 * BLOCK_SIZE];
        let leaves: Vec<[u8; 32]> = data.chunks(BLOCK_SIZE).map(sha).collect();
        let pair = |a: &[u8; 32], b: &[u8; 32]| sha(&[a.as_slice(), b.as_slice()].concat());
        let expect = pair(&pair(&leaves[0], &leaves[1]), &pair(&leaves[2], &[0; 32]));
        assert_eq!(file_root(&data), expect);
        assert_ne!(file_root(&data), pair(&pair(&leaves[0], &leaves[1]), &pair(&leaves[2], &leaves[2])));
    }

    #[test]
    fn a_pad_hash_is_a_subtree_of_zero_leaves() {
        assert_eq!(pad_hash(0), [0; 32]);
        assert_eq!(pad_hash(2), merkle_root(&[[0; 32]; 4], [0; 32]));
        assert_eq!(piece_levels(16 * 1024), 0);
        assert_eq!(piece_levels(64 * 1024), 2);
    }

    #[test]
    fn the_layer_and_the_whole_file_give_one_root() {
        // Five pieces of 32 KiB, the last one short: the layer route pads
        // with subtrees of zero leaves, and must agree with hashing the file.
        let piece = 32 * 1024u32;
        let data: Vec<u8> = (0..(4 * piece as usize + 5000)).map(|i| (i % 251) as u8).collect();
        let layer: Vec<[u8; 32]> = data.chunks(piece as usize).map(|p| piece_layer_hash(piece, p)).collect();
        assert_eq!(root_from_layer(piece, &layer), file_root(&data));
    }

    #[test]
    fn verify_piece_checks_the_v1_hash() {
        let data = b"piece data".to_vec();
        let h = hash_piece_v1(&data);
        assert_eq!(verify_piece(&data, Some(&h)), PieceVerdict::Valid);
        assert_eq!(verify_piece(&data, Some(&[0u8; 20])), PieceVerdict::Invalid);
        assert_eq!(verify_piece(&data, None), PieceVerdict::Invalid);
    }

    #[test]
    fn detection_reports_a_known_path() {
        let p = detect_sha1_path();
        assert!(matches!(
            p,
            HashPath::ShaNi | HashPath::Avx2 | HashPath::Software
        ));
        assert!(!p.as_str().is_empty());
        assert!(!detect_sha256_path().as_str().is_empty());
    }
}

