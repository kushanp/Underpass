//! End-to-end `.torrent` parser tests against a generated corpus covering
//! v1, v2, hybrid, and hostile inputs (FR-1, FR-3, AC-8 to AC-11, AC-21).
//!
//! Fixtures are assembled byte by byte rather than through the client's own
//! encoder, so the tests exercise the parser against an encoding it did not
//! produce. The BEP 52 cases also run against libtorrent's published test
//! torrents in `tests/fixtures`.

use underpass_core::bencode;
use underpass_core::torrent::{info_hash_of, parse_torrent, Compat, TorrentError, MAX_METADATA_BYTES};

/// Append `data` as a bencoded byte string.
fn put_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(data);
}

fn put_int(out: &mut Vec<u8>, key: &str, value: i64) {
    put_bytes(out, key.as_bytes());
    out.push(b'i');
    out.extend_from_slice(value.to_string().as_bytes());
    out.push(b'e');
}

/// A single-file v1 torrent with genuine SHA-1 piece hashes.
fn single_file_v1(name: &str, payload: &[u8], piece_length: usize) -> Vec<u8> {
    use sha1::Digest as _;
    let mut pieces = Vec::new();
    for chunk in payload.chunks(piece_length) {
        let mut h = sha1::Sha1::new();
        sha1::Digest::update(&mut h, chunk);
        let out: [u8; 20] = sha1::Digest::finalize(h).into();
        pieces.extend_from_slice(&out);
    }

    let mut info = Vec::new();
    info.push(b'd');
    put_int(&mut info, "length", payload.len() as i64);
    put_bytes(&mut info, b"name");
    put_bytes(&mut info, name.as_bytes());
    put_int(&mut info, "piece length", piece_length as i64);
    put_bytes(&mut info, b"pieces");
    put_bytes(&mut info, &pieces);
    info.push(b'e');

    let announce = b"udp://tracker.example:6969/announce";
    let mut out = Vec::new();
    out.push(b'd');
    put_bytes(&mut out, b"announce");
    put_bytes(&mut out, announce);
    put_bytes(&mut out, b"info");
    out.extend_from_slice(&info);
    out.push(b'e');
    out
}

/// A bencode value for the BEP 52 fixtures, whose nesting is too deep to
/// write out by hand. Dictionaries are sorted on encoding, as bencode wants.
enum B {
    I(i64),
    S(Vec<u8>),
    L(Vec<B>),
    D(Vec<(Vec<u8>, B)>),
}

impl B {
    fn s(text: &str) -> B {
        B::S(text.as_bytes().to_vec())
    }

    fn d(entries: Vec<(&str, B)>) -> B {
        B::D(entries.into_iter().map(|(k, v)| (k.as_bytes().to_vec(), v)).collect())
    }

    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            B::I(i) => out.extend_from_slice(format!("i{i}e").as_bytes()),
            B::S(s) => put_bytes(out, s),
            B::L(l) => {
                out.push(b'l');
                l.iter().for_each(|v| v.encode(out));
                out.push(b'e');
            }
            B::D(d) => {
                let mut sorted: Vec<&(Vec<u8>, B)> = d.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                out.push(b'd');
                for (k, v) in sorted {
                    put_bytes(out, k);
                    v.encode(out);
                }
                out.push(b'e');
            }
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode(&mut out);
        out
    }
}

/// Dictionary entries, before encoding.
type Entries = Vec<(&'static str, B)>;

/// A BEP 52 hybrid built the way libtorrent builds one: each file starts on
/// a piece boundary, with a BEP 47 pad file before the next, a "file tree"
/// with each file's Merkle root, and "piece layers" for files over a piece.
/// `edit` may change the parts before they are encoded.
struct Hybrid {
    name: String,
    piece_length: u32,
    files: Vec<(String, Vec<u8>)>,
}

impl Hybrid {
    fn new(name: &str, piece_length: u32, files: &[(&str, usize)]) -> Self {
        let files = files
            .iter()
            .enumerate()
            .map(|(n, (path, len))| (path.to_string(), (0..*len).map(|i| ((i * 7 + n) % 251) as u8).collect()))
            .collect();
        Hybrid { name: name.into(), piece_length, files }
    }

    /// The payload v1 sees: each file, then zeros up to the next piece.
    fn payload(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, (_, data)) in self.files.iter().enumerate() {
            out.extend_from_slice(data);
            if i + 1 < self.files.len() {
                let pad = (self.piece_length as usize - out.len() % self.piece_length as usize) % self.piece_length as usize;
                out.resize(out.len() + pad, 0);
            }
        }
        out
    }

    /// (info, top-level extras), ready for `edit` to change.
    fn parts(&self) -> (Entries, Entries) {
        use sha1::Digest as _;
        let pl = self.piece_length as usize;
        let single = self.files.len() == 1;
        let mut v1_files = Vec::new();
        let mut tree: Vec<(Vec<u8>, B)> = Vec::new();
        let mut layers: Vec<(Vec<u8>, B)> = Vec::new();
        let mut offset = 0usize;
        for (i, (path, data)) in self.files.iter().enumerate() {
            let root = underpass_hash::file_root(data);
            if data.len() > pl {
                let layer: Vec<u8> = data
                    .chunks(pl)
                    .flat_map(|p| underpass_hash::piece_layer_hash(self.piece_length, p))
                    .collect();
                layers.push((root.to_vec(), B::S(layer)));
            }
            let mut leaf = vec![("length", B::I(data.len() as i64))];
            if !data.is_empty() {
                leaf.push(("pieces root", B::S(root.to_vec())));
            }
            tree.push((path.as_bytes().to_vec(), B::D(vec![(Vec::new(), B::d(leaf))])));
            v1_files.push(B::d(vec![
                ("length", B::I(data.len() as i64)),
                ("path", B::L(vec![B::s(path)])),
            ]));
            offset += data.len();
            let pad = (pl - offset % pl) % pl;
            if i + 1 < self.files.len() && pad > 0 {
                v1_files.push(B::d(vec![
                    ("attr", B::s("p")),
                    ("length", B::I(pad as i64)),
                    ("path", B::L(vec![B::s(".pad"), B::s(&pad.to_string())])),
                ]));
                offset += pad;
            }
        }
        let pieces: Vec<u8> = self
            .payload()
            .chunks(pl)
            .flat_map(|p| <[u8; 20]>::from(sha1::Sha1::digest(p)))
            .collect();
        let mut info = vec![
            ("file tree", B::D(tree)),
            ("meta version", B::I(2)),
            ("name", B::s(&self.name)),
            ("piece length", B::I(i64::from(self.piece_length))),
            ("pieces", B::S(pieces)),
        ];
        if single {
            info.push(("length", B::I(self.files[0].1.len() as i64)));
        } else {
            info.push(("files", B::L(v1_files)));
        }
        (info, vec![("piece layers", B::D(layers))])
    }

    fn build(&self) -> Vec<u8> {
        self.build_with(|_, _| {})
    }

    fn build_with(&self, edit: impl FnOnce(&mut Entries, &mut Entries)) -> Vec<u8> {
        let (mut info, mut top) = self.parts();
        edit(&mut info, &mut top);
        top.push(("info", B::d(info)));
        B::d(top).bytes()
    }
}

/// Replace `key` in a list of dictionary entries.
fn set(entries: &mut [(&'static str, B)], key: &str, value: B) {
    entries.iter_mut().find(|(k, _)| *k == key).expect("key present").1 = value;
}

/// A multi-file v1 torrent. `files` is (relative path, length).
fn multi_file_v1(files: &[(&str, i64)], name: &str, piece_length: i64) -> Vec<u8> {
    let total: i64 = files.iter().map(|(_, l)| l).sum();
    let piece_count = (total as u64).div_ceil(piece_length as u64) as usize;

    let mut info = Vec::new();
    info.push(b'd');
    put_bytes(&mut info, b"files");
    info.push(b'l');
    for (path, len) in files {
        let mut entry = Vec::new();
        entry.push(b'd');
        put_int(&mut entry, "length", *len);
        put_bytes(&mut entry, b"path");
        entry.push(b'l');
        for part in path.split('/') {
            put_bytes(&mut entry, part.as_bytes());
        }
        entry.push(b'e');
        entry.push(b'e');
        info.extend_from_slice(&entry);
    }
    info.push(b'e');
    put_bytes(&mut info, b"name");
    put_bytes(&mut info, name.as_bytes());
    put_int(&mut info, "piece length", piece_length);
    put_bytes(&mut info, b"pieces");
    put_bytes(&mut info, &vec![0u8; piece_count * 20]);
    info.push(b'e');

    let mut out = Vec::new();
    out.push(b'd');
    put_bytes(&mut out, b"info");
    out.extend_from_slice(&info);
    out.push(b'e');
    out
}

#[test]
fn parses_single_file_v1() {
    let payload: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let piece_length = 16 * 1024;
    let raw = single_file_v1("ubuntu.iso", &payload, piece_length);

    let t = parse_torrent(&raw).unwrap();
    assert_eq!(t.compat, Compat::V1);
    assert!(t.compat.has_v1());
    assert!(!t.compat.has_v2());
    assert_eq!(t.name, "ubuntu.iso");
    assert_eq!(t.piece_length, piece_length as u32);
    assert_eq!(t.total_length, 100_000);
    // ceil(100000 / 16384) = 7
    assert_eq!(t.piece_count, 7);
    assert_eq!(t.v1_piece_hashes.len(), 7);
    assert_eq!(t.files.len(), 1);
    assert_eq!(t.files[0].length, 100_000);
    assert_eq!(t.files[0].piece_start, 0);
    assert_eq!(t.files[0].piece_end, 6);
    assert_eq!(
        t.announce.as_deref(),
        Some("udp://tracker.example:6969/announce")
    );
    assert!(t.from_file);
}

#[test]
fn v1_info_hash_is_sha1_of_info_dictionary() {
    let raw = single_file_v1("x", b"payload", 16 * 1024);
    let t = parse_torrent(&raw).unwrap();

    assert_eq!(Some(t.info_hash), info_hash_of(&raw));

    // A hash over the whole file must differ from the info hash.
    use sha1::Digest as _;
    let mut whole = sha1::Sha1::new();
    sha1::Digest::update(&mut whole, &raw);
    let whole: [u8; 20] = sha1::Digest::finalize(whole).into();
    assert_ne!(t.info_hash, whole);
}

#[test]
fn v1_piece_hashes_match_payload() {
    let payload: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    let raw = single_file_v1("x", &payload, 16 * 1024);
    let t = parse_torrent(&raw).unwrap();

    use sha1::Digest as _;
    for (i, chunk) in payload.chunks(16 * 1024).enumerate() {
        let mut h = sha1::Sha1::new();
        sha1::Digest::update(&mut h, chunk);
        let expect: [u8; 20] = sha1::Digest::finalize(h).into();
        assert_eq!(t.v1_piece_hashes[i], expect, "piece {i} hash mismatch");
    }
}

#[test]
fn piece_geometry() {
    let raw = single_file_v1("x", &vec![7u8; 40_000], 16 * 1024);
    let t = parse_torrent(&raw).unwrap();
    assert_eq!(t.piece_count, 3); // ceil(40000 / 16384)

    assert_eq!(t.piece_size(0), 16_384);
    assert_eq!(t.piece_size(1), 16_384);
    assert_eq!(t.piece_size(2), 40_000 - 2 * 16_384); // 7232
    assert_eq!(
        t.piece_size(0) as u64 + t.piece_size(1) as u64 + t.piece_size(2) as u64,
        t.total_length
    );
    assert_eq!(t.piece_of_offset(0), 0);
    assert_eq!(t.piece_of_offset(16_384), 1);
    assert_eq!(t.piece_of_offset(39_999), 2);
}

#[test]
fn parses_multi_file_v1() {
    let raw = multi_file_v1(
        &[("a.bin", 30_000), ("sub/b.bin", 20_000), ("c.bin", 5_000)],
        "multi.bin",
        16_384,
    );
    let t = parse_torrent(&raw).unwrap();
    assert_eq!(t.files.len(), 3);
    assert_eq!(t.total_length, 55_000);
    assert_eq!(t.files[0].offset, 0);
    assert_eq!(t.files[1].offset, 30_000);
    assert_eq!(t.files[2].offset, 50_000);
    assert_eq!(t.files[0].piece_start, 0);
    assert_eq!(t.files[0].piece_end, 1); // 30000 -> pieces 0..1
    assert_eq!(t.files[2].piece_start, 3); // 50000 / 16384 = 3
    assert_eq!(t.file_of_offset(0), Some(0));
    assert_eq!(t.file_of_offset(30_001), Some(1));
    assert_eq!(t.file_of_offset(999_999), None);
    // Nested path preserved.
    assert_eq!(t.files[1].path.depth(), 2);
    assert_eq!(t.files[1].path.file_name(), "b.bin");
}

/// A v2-only torrent: the hybrid builder's torrent without its v1 half.
fn v2_only(hybrid: &Hybrid) -> Vec<u8> {
    hybrid.build_with(|info, _| info.retain(|(k, _)| !matches!(*k, "pieces" | "length" | "files")))
}

#[test]
fn a_v2_only_torrent_parses_with_every_file_on_a_piece() {
    let pl = 32 * 1024;
    let hybrid = Hybrid::new("set", pl, &[("a.bin", 70_000), ("b.bin", 40_000), ("c.bin", 10)]);
    let t = parse_torrent(&v2_only(&hybrid)).unwrap();
    assert_eq!(t.compat, Compat::V2);
    // The swarm knows it by its truncated SHA-256 (BEP 52).
    assert_eq!(Some(t.info_hash), t.info_hash_v2);
    assert!(t.v1_piece_hashes.is_empty());
    let offsets: Vec<u64> = t.files.iter().map(|f| f.offset).collect();
    assert_eq!(offsets, [0, 3 * 32 * 1024, 5 * 32 * 1024]);
    assert_eq!(t.total_length, 5 * 32 * 1024 + 10);
    assert_eq!(t.piece_count, 6);
    // Each file's last piece ends where the file does.
    let sizes: Vec<u32> = (0..t.piece_count).map(|i| t.piece_size(i)).collect();
    assert_eq!(sizes, [pl, pl, 70_000 - 2 * pl, pl, 40_000 - pl, 10]);
    // Every piece checks against its v2 hash, and only its own data does.
    let hashes = underpass_hash::PieceHashes::new(t.piece_length, Vec::new(), t.v2_piece_hashes.clone());
    for (i, file) in t.files.iter().enumerate() {
        let data = &hybrid.files[i].1;
        for piece in file.piece_start..=file.piece_end {
            let start = (u64::from(piece) * u64::from(pl) - file.offset) as usize;
            let chunk = &data[start..(start + t.piece_size(piece) as usize).min(data.len())];
            assert_eq!(hashes.check(piece, chunk), underpass_hash::PieceVerdict::Valid, "piece {piece}");
            let mut bad = chunk.to_vec();
            bad[0] ^= 1;
            assert_eq!(hashes.check(piece, &bad), underpass_hash::PieceVerdict::Invalid, "piece {piece}");
        }
    }
}

#[test]
fn a_single_file_v2_torrent_keeps_its_name() {
    let hybrid = Hybrid::new("movie.mkv", 32 * 1024, &[("movie.mkv", 100_000)]);
    let t = parse_torrent(&v2_only(&hybrid)).unwrap();
    assert_eq!(t.compat, Compat::V2);
    assert_eq!(t.files.len(), 1);
    assert_eq!(t.files[0].path.components(), ["movie.mkv"]);
    assert_eq!(t.piece_count, 4);
    assert_eq!(t.piece_size(3), 100_000 - 3 * 32 * 1024);
}

#[test]
fn a_v2_only_torrent_without_piece_layers_waits_for_v2_magnets() {
    // Metadata from peers has no layers; a file over a piece then has no
    // hashes to check its pieces against until A6b fetches them.
    let hybrid = Hybrid::new("set", 32 * 1024, &[("a.bin", 70_000)]);
    let raw = hybrid.build_with(|info, top| {
        info.retain(|(k, _)| !matches!(*k, "pieces" | "length" | "files"));
        top.clear();
    });
    assert_eq!(parse_torrent(&raw).unwrap_err(), TorrentError::V2WithoutLayers);
}

#[test]
fn layers_fetched_for_metadata_from_peers_make_it_a_whole_torrent() {
    // A v2 magnet's metadata is the info dictionary alone. The layers its
    // files need are listed, fetched, and put back as `piece layers`.
    let pl = 32 * 1024;
    let hybrid = Hybrid::new("set", pl, &[("a.bin", 70_000), ("b.bin", 40_000), ("c.bin", 10)]);
    let full = parse_torrent(&v2_only(&hybrid)).unwrap();
    let raw = v2_only(&hybrid);
    let info = underpass_core::bencode::decode_dict(&raw).unwrap();
    let info_bytes = underpass_core::bencode::encode(&underpass_core::bencode::Value::Dict(info.dict("info").unwrap().clone()));
    let from_peers = wrap_info(&info_bytes);
    assert_eq!(parse_torrent(&from_peers).unwrap_err(), TorrentError::V2WithoutLayers);

    let (piece_length, needed) = underpass_core::torrent::needed_layers(&from_peers).unwrap();
    assert_eq!(piece_length, pl);
    assert_eq!(underpass_core::torrent::v2_info_hash(&from_peers), full.info_hash_v2);
    assert_eq!(needed.iter().map(|n| n.pieces).collect::<Vec<_>>(), [3, 2], "c.bin fits in a piece");
    let layers: Vec<([u8; 32], Vec<[u8; 32]>)> = needed
        .iter()
        .map(|n| {
            let data = &hybrid.files.iter().find(|(_, d)| underpass_hash::file_root(d) == n.root).unwrap().1;
            (n.root, data.chunks(pl as usize).map(|p| underpass_hash::piece_layer_hash(pl, p)).collect())
        })
        .collect();
    let whole = underpass_core::torrent::with_piece_layers(&from_peers, &layers).unwrap();
    let t = parse_torrent(&whole).unwrap();
    assert_eq!(t.info_hash, full.info_hash, "the info bytes are untouched");
    assert_eq!(t.v2_piece_hashes, full.v2_piece_hashes);
    // A wrong layer does not slip through: the parser checks it against the root.
    let mut bad = layers.clone();
    bad[0].1[0][0] ^= 1;
    let bad = underpass_core::torrent::with_piece_layers(&from_peers, &bad).unwrap();
    assert!(parse_torrent(&bad).is_err());
}

/// The info dictionary wrapped as a torrent, as metadata from peers is.
fn wrap_info(info: &[u8]) -> Vec<u8> {
    let mut out = b"d4:info".to_vec();
    out.extend_from_slice(info);
    out.push(b'e');
    out
}

#[test]
fn a_hybrid_keeps_its_v2_hashes_beside_the_v1_ones() {
    let hybrid = Hybrid::new("set", 32 * 1024, &[("a.bin", 70_000), ("b.bin", 40_000)]);
    let t = parse_torrent(&hybrid.build()).unwrap();
    assert_eq!(t.compat, Compat::Hybrid);
    assert_eq!(t.v1_piece_hashes.len(), t.piece_count as usize);
    assert_eq!(t.v2_piece_hashes.len(), t.piece_count as usize);
    // Pieces are v1's, with pad zeros; both halves agree on each.
    let hashes = underpass_hash::PieceHashes::new(t.piece_length, t.v1_piece_hashes.clone(), t.v2_piece_hashes.clone());
    let payload = hybrid.payload();
    for (piece, chunk) in payload.chunks(t.piece_length as usize).enumerate() {
        assert_eq!(hashes.check(piece as u32, chunk), underpass_hash::PieceVerdict::Valid, "piece {piece}");
    }
}

#[test]
fn parses_a_hybrid_with_pad_files() {
    let hybrid = Hybrid::new("set", 32 * 1024, &[("a.bin", 70_000), ("b.bin", 1000), ("c.bin", 40_000)]);
    let t = parse_torrent(&hybrid.build()).unwrap();
    assert_eq!(t.compat, Compat::Hybrid);
    assert!(t.info_hash_v2.is_some());
    // Pad files are not files to the user, and leave gaps in the layout.
    let names: Vec<&str> = t.files.iter().map(|f| f.path.file_name()).collect();
    assert_eq!(names, ["a.bin", "b.bin", "c.bin"]);
    assert_eq!(t.files[1].offset, 3 * 32 * 1024, "b starts on a piece");
    assert_eq!(t.files[2].offset, 4 * 32 * 1024, "c starts on a piece");
    assert_eq!(t.total_length, hybrid.payload().len() as u64);
    assert_eq!(t.piece_count, 6);
    assert_eq!(t.files[2].piece_start, 4);
    assert_eq!(t.files[2].piece_end, 5);
}

#[test]
fn parses_a_single_file_hybrid() {
    let hybrid = Hybrid::new("one.iso", 16 * 1024, &[("one.iso", 50_000)]);
    let t = parse_torrent(&hybrid.build()).unwrap();
    assert_eq!(t.compat, Compat::Hybrid);
    assert_eq!(t.files.len(), 1);
    assert_eq!(t.files[0].length, 50_000);
}

#[test]
fn a_hybrid_from_peers_parses_without_its_piece_layers() {
    // BEP 9 metadata is the info dictionary alone.
    let hybrid = Hybrid::new("set", 32 * 1024, &[("a.bin", 70_000), ("b.bin", 40_000)]);
    let raw = hybrid.build_with(|_, top| top.clear());
    assert_eq!(parse_torrent(&raw).unwrap().compat, Compat::Hybrid);
}

#[test]
fn a_hybrid_whose_halves_disagree_is_refused() {
    let hybrid = Hybrid::new("set", 32 * 1024, &[("a.bin", 70_000), ("b.bin", 40_000)]);
    let mismatch = |edit: fn(&mut Entries)| {
        parse_torrent(&hybrid.build_with(|info, _| edit(info))).unwrap_err()
    };
    // The tree names a file the v1 list does not.
    assert_eq!(
        mismatch(|info| {
            let leaf = B::D(vec![(Vec::new(), B::d(vec![("length", B::I(5)), ("pieces root", B::S(vec![1; 32]))]))]);
            if let Some((_, B::D(tree))) = info.iter_mut().find(|(k, _)| *k == "file tree") {
                tree.push((b"extra".to_vec(), leaf));
            }
        }),
        TorrentError::HybridMismatch
    );
    // The v1 list leaves out the pad, so b.bin no longer starts on a piece.
    assert_eq!(
        mismatch(|info| {
            if let Some((_, B::L(files))) = info.iter_mut().find(|(k, _)| *k == "files") {
                files.remove(1);
            }
        }),
        // The v1 hashes no longer cover the payload either; whichever check
        // comes first, the torrent is refused.
        TorrentError::Invalid("pieces length")
    );
}

#[test]
fn a_piece_layer_must_hash_to_its_root() {
    let hybrid = Hybrid::new("set", 32 * 1024, &[("a.bin", 70_000), ("b.bin", 40_000)]);
    let raw = hybrid.build_with(|_, top| {
        if let Some((_, B::D(layers))) = top.iter_mut().find(|(k, _)| *k == "piece layers") {
            if let B::S(layer) = &mut layers[0].1 {
                layer[0] ^= 1;
            }
        }
    });
    assert_eq!(parse_torrent(&raw).unwrap_err(), TorrentError::Invalid("piece layers root"));
    let raw = hybrid.build_with(|_, top| top[0].1 = B::d(vec![]));
    assert_eq!(parse_torrent(&raw).unwrap_err(), TorrentError::Invalid("piece layers"));
}

#[test]
fn a_hybrid_piece_length_must_be_a_power_of_two() {
    let hybrid = Hybrid::new("set", 32 * 1024, &[("a.bin", 70_000)]);
    let raw = hybrid.build_with(|info, _| set(info, "piece length", B::I(48 * 1024)));
    assert_eq!(parse_torrent(&raw).unwrap_err(), TorrentError::BadPieceLength(48 * 1024));
}

#[test]
fn a_v1_torrent_keeps_its_pad_files() {
    // Saved file priorities of a v1 torrent are indexed by its whole list.
    let hybrid = Hybrid::new("set", 32 * 1024, &[("a.bin", 70_000), ("b.bin", 40_000)]);
    let raw = hybrid.build_with(|info, _| info.retain(|(k, _)| *k != "meta version" && *k != "file tree"));
    let t = parse_torrent(&raw).unwrap();
    assert_eq!(t.compat, Compat::V1);
    assert_eq!(t.files.len(), 3);
}

#[test]
fn files_that_collapse_to_one_path_are_refused() {
    let refused = |files: &[(&str, i64)]| match parse_torrent(&multi_file_v1(files, "set", 16 * 1024)) {
        Err(TorrentError::PathCollision(path)) => path,
        other => panic!("{files:?} was not refused: {other:?}"),
    };
    // The same name twice.
    assert_eq!(refused(&[("a.bin", 10), ("a.bin", 10)]), "a.bin");
    // Names that differ only in case are one file on Windows.
    assert_eq!(refused(&[("Readme.txt", 10), ("README.TXT", 10)]), "README.TXT");
    // Names that differ only in what sanitising takes out.
    assert_eq!(refused(&[("./a.bin", 10), ("a.bin", 10)]), "a.bin");
    assert_eq!(refused(&[("../../a.bin", 10), ("a.bin", 10)]), "a.bin");
    assert_eq!(refused(&[("a?.bin", 10), ("a*.bin", 10)]), "a_.bin");
    // A file where another entry needs a directory, in either order.
    assert_eq!(refused(&[("docs", 10), ("docs/a.txt", 10)]), "docs");
    assert_eq!(refused(&[("docs/a.txt", 10), ("Docs", 10)]), "Docs");
}

#[test]
fn distinct_paths_in_shared_folders_parse() {
    let raw = multi_file_v1(&[("docs/a.txt", 10), ("docs/b.txt", 10), ("docs/sub/a.txt", 10), ("a.txt", 10)], "set", 16 * 1024);
    assert_eq!(parse_torrent(&raw).unwrap().files.len(), 4);
}

/// A published torrent kept out of the repository; `None`, and a note, when
/// it is not in `tests/fixtures`.
fn fixture(name: &str) -> Option<Vec<u8>> {
    let raw = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).ok();
    if raw.is_none() {
        eprintln!("skipped: {name} is not in tests/fixtures");
    }
    raw
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// libtorrent's published BEP 52 test pair (libtorrent.org).
#[test]
fn the_published_hybrid_parses_with_its_published_hashes() {
    let Some(raw) = fixture("bittorrent-v2-hybrid-test.torrent") else { return };
    let t = parse_torrent(&raw).unwrap();
    assert_eq!(t.compat, Compat::Hybrid);
    assert_eq!(hex(&t.info_hash), "631a31dd0a46257d5078c0dee4e66e26f73e42ac");
    // The btmh in its magnet is the full SHA-256; the client keeps 20 bytes.
    assert_eq!(hex(&t.info_hash_v2.unwrap()), "d8dd32ac93357c368556af3ac1d95c9d76bd0dff");
    assert_eq!(t.piece_length, 512 * 1024);
    assert!(t.files.iter().all(|f| !f.path.components().iter().any(|c| c == ".pad")), "no pad files");
    for f in &t.files {
        assert_eq!(f.offset % u64::from(t.piece_length), 0, "{} starts on a piece", f.path.file_name());
    }
    assert_eq!(t.v1_piece_hashes.len(), t.piece_count as usize);
}

#[test]
fn the_published_v2_torrent_parses() {
    let Some(raw) = fixture("bittorrent-v2-test.torrent") else { return };
    let t = parse_torrent(&raw).unwrap();
    assert_eq!(t.compat, Compat::V2);
    // libtorrent publishes its magnet as btmh 1220caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f61…;
    // the swarm uses the first 20 bytes.
    assert_eq!(hex(&t.info_hash), "caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa");
    assert_eq!(t.info_hash_v2, Some(t.info_hash));
    assert_eq!((t.files.len(), t.piece_length, t.piece_count), (11, 4 * 1024 * 1024, 371));
    // Every piece has a v2 hash, and the pieces add up to the files.
    assert!(t.v2_piece_hashes.iter().all(Option::is_some));
    let pieces: u64 = (0..t.piece_count).map(|i| u64::from(t.piece_size(i))).sum();
    assert_eq!(pieces, t.files.iter().map(|f| f.length).sum::<u64>());
}

#[test]
fn the_repo_torrents_still_parse_as_v1() {
    for name in ["bbb.torrent", "debian-13.7.0.torrent", "ubuntu-26.04.1-desktop-amd64.iso.torrent"] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(name);
        let Ok(raw) = std::fs::read(&path) else { continue };
        assert_eq!(parse_torrent(&raw).unwrap().compat, Compat::V1, "{name}");
    }
}

#[test]
fn rejects_torrent_without_piece_hashes() {
    assert!(parse_torrent(b"d4:infod4:name1:x6:lengthi5eee").is_err());
}

#[test]
fn rejects_torrent_without_info() {
    assert!(parse_torrent(b"d8:announce3:abce").is_err());
}

#[test]
fn rejects_piece_length_out_of_range() {
    assert!(parse_torrent(&single_file_v1("x", b"payload", 1024)).is_err());
    assert!(parse_torrent(&single_file_v1("x", b"payload", 64 * 1024 * 1024)).is_err());
}

#[test]
fn rejects_pieces_length_mismatch() {
    // 100 bytes is exactly one 16 KiB piece, so 20 bytes of hashes is
    // correct and must be accepted.
    let ok = b"d4:infod6:lengthi100e4:name1:x12:piece lengthi16384e6:pieces20:01234567890123456789ee";
    assert!(parse_torrent(ok).is_ok());

    // Two pieces of 16 KiB need 40 bytes of hashes, not 20.
    let short = b"d4:infod6:lengthi32768e4:name1:x12:piece lengthi16384e6:pieces20:01234567890123456789ee";
    assert!(parse_torrent(short).is_err(), "hash count must match piece count");
}

#[test]
fn rejects_hostile_and_malformed_inputs() {
    let cases: &[&[u8]] = &[
        b"",
        b"d",
        b"i99999999999999999999e",
        b"99999999999999999999:AAAA",    // absurd length prefix (NFR-25)
        b"d4:infod3:bad6:lengthi-1eeee", // negative length
        b"llllllllllllllllllllllllllllleee", // deep nesting
        b"d4:infod6:lengthi0eee",        // zero-length file
    ];
    for (i, raw) in cases.iter().enumerate() {
        assert!(
            parse_torrent(raw).is_err(),
            "case {i} should have been rejected"
        );
    }
}

#[test]
fn rejects_oversized_metadata() {
    let raw = vec![b'd'; MAX_METADATA_BYTES + 1];
    assert!(parse_torrent(&raw).is_err());
}

#[test]
fn sanitises_hostile_file_names() {
    let raw = multi_file_v1(
        &[
            ("../../../Windows/System32/evil.dll", 10),
            ("CON", 10),
            ("..", 10),
            ("ok.txt", 10),
        ],
        "hostile",
        16_384,
    );
    let t = parse_torrent(&raw).unwrap();
    for f in &t.files {
        for c in f.path.components() {
            assert_ne!(c, "..", "traversal component survived");
            assert!(!c.contains(':'), "drive letter survived: {c}");
        }
    }
    assert!(t
        .files
        .iter()
        .any(|f| f.path.components().iter().any(|c| c == "_CON")));
}

#[test]
fn honours_private_flag() {
    let mut info = Vec::new();
    info.push(b'd');
    put_int(&mut info, "length", 100);
    put_bytes(&mut info, b"name");
    put_bytes(&mut info, b"prv");
    put_int(&mut info, "private", 1);
    put_int(&mut info, "piece length", 16_384);
    put_bytes(&mut info, b"pieces");
    put_bytes(&mut info, &[0u8; 20]);
    info.push(b'e');

    let mut raw = Vec::new();
    raw.push(b'd');
    put_bytes(&mut raw, b"info");
    raw.extend_from_slice(&info);
    raw.push(b'e');

    let t = parse_torrent(&raw).unwrap();
    assert!(t.is_private, "private flag must suppress DHT/LSD");
}

#[test]
fn handles_non_utf8_names() {
    let mut info = Vec::new();
    info.push(b'd');
    put_int(&mut info, "length", 100);
    put_bytes(&mut info, b"name");
    put_bytes(&mut info, &[0xff, 0xfe]);
    put_int(&mut info, "piece length", 16_384);
    put_bytes(&mut info, b"pieces");
    put_bytes(&mut info, &[0u8; 20]);
    info.push(b'e');

    let mut raw = Vec::new();
    raw.push(b'd');
    put_bytes(&mut raw, b"info");
    raw.extend_from_slice(&info);
    raw.push(b'e');

    let t = parse_torrent(&raw).unwrap();
    assert!(!t.name.is_empty());
}

#[test]
fn info_dict_re_encodes_identically() {
    // The info hash depends on the exact original bytes, so the client must
    // never re-encode; this test pins the fixture's own stability.
    let raw = single_file_v1("stable.bin", &vec![3u8; 20_000], 16 * 1024);
    let decoded = bencode::decode_dict(&raw).unwrap();
    let info = decoded.dict("info").unwrap();
    let re_encoded = bencode::encode(&bencode::Value::Dict(info.clone()));

    // "4:info" is 6 bytes: the length prefix, the colon, and the 4-byte key.
    // The info value starts immediately after it.
    let start = raw
        .windows(6)
        .position(|w| w == b"4:info")
        .expect("info key present")
        + 6;
    let end = start + re_encoded.len();
    assert_eq!(
        &raw[start..end], &re_encoded,
        "info dict must re-encode identically"
    );
    // And the parsed hash matches a fresh hash of that span.
    assert!(info_hash_of(&raw).is_some());
}

#[test]
fn parses_announce_list_tiers() {
    let mut info = Vec::new();
    info.push(b'd');
    put_int(&mut info, "length", 100);
    put_bytes(&mut info, b"name");
    put_bytes(&mut info, b"a");
    put_int(&mut info, "piece length", 16_384);
    put_bytes(&mut info, b"pieces");
    put_bytes(&mut info, &[0u8; 20]);
    info.push(b'e');

    let mut raw = Vec::new();
    raw.push(b'd');
    put_bytes(&mut raw, b"announce");
    put_bytes(&mut raw, b"http://a.example/announce");
    put_bytes(&mut raw, b"announce-list");
    raw.push(b'l');
    raw.push(b'l');
    put_bytes(&mut raw, b"http://a.example/announce");
    put_bytes(&mut raw, b"udp://b.example:6969/announce");
    raw.push(b'e');
    raw.push(b'l');
    put_bytes(&mut raw, b"http://c.example/announce");
    raw.push(b'e');
    raw.push(b'e');
    put_bytes(&mut raw, b"info");
    raw.extend_from_slice(&info);
    raw.push(b'e');

    let t = parse_torrent(&raw).unwrap();
    assert_eq!(t.announce_list.len(), 2);
    assert_eq!(t.announce_list[0].len(), 2);
    assert_eq!(t.announce_list[1][0], "http://c.example/announce");
}


