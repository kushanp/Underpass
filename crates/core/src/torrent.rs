//! `.torrent` parsing for BitTorrent v1, v2 (BEP 52), and hybrid torrents
//! (FR-1, FR-3), plus magnet links (FR-2).

use crate::bencode::{self, Dict, Value};
use crate::sanitize::SafePath;
use sha2::Digest as _;
use std::collections::BTreeMap;

/// Info-hash algorithm compatibility (FR-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compat {
    /// v1 only: SHA-1 piece hashes.
    V1,
    /// v2 only: a SHA-256 Merkle tree per file (BEP 52). The parser refuses
    /// these until v2 downloads exist (§1.3, PLAN-architecture.md A6).
    V2,
    /// Hybrid: a v1 info dictionary that also carries a v2 file tree
    /// (BEP 52). It downloads through its v1 half.
    Hybrid,
    /// A hybrid whose v1 piece hashes turn out not to match its v2 trees
    /// when the data is checked against both. Such a torrent must be refused
    /// (FR-3); only v2 verification, with A6, can find it.
    HybridUnreconcilable,
}

impl Compat {
    pub fn has_v1(self) -> bool {
        matches!(self, Compat::V1 | Compat::Hybrid)
    }
    pub fn has_v2(self) -> bool {
        matches!(self, Compat::V2 | Compat::Hybrid)
    }
    pub fn is_usable(self) -> bool {
        !matches!(self, Compat::HybridUnreconcilable)
    }
}

/// One file inside a torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Sanitised path relative to the download root (NFR-33).
    pub path: SafePath,
    pub length: u64,
    /// Byte offset of this file within the concatenated torrent payload.
    pub offset: u64,
    /// Index of the first piece this file touches.
    pub piece_start: u32,
    /// Index of the last piece this file touches.
    pub piece_end: u32,
}

/// A parsed torrent, before any data exists on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Torrent {
    /// The hash the swarm knows the torrent by, in the handshake, with
    /// trackers and in the DHT: the SHA-1 of the bencoded `info` dictionary
    /// for v1 and hybrid torrents, and for a v2-only one the same truncated
    /// SHA-256 as `info_hash_v2` (BEP 52).
    pub info_hash: [u8; 20],
    /// First 20 bytes of SHA-256 of the bencoded `info` dictionary (v2
    /// identifier), present when the torrent carries a v2 `info dict`.
    pub info_hash_v2: Option<[u8; 20]>,
    pub compat: Compat,
    /// Display name, always non-empty after sanitisation.
    pub name: String,
    /// Whether the torrent came from a file or a magnet link.
    pub from_file: bool,
    /// The original `.torrent` bytes, retained for re-announce and export.
    pub metadata: Option<Vec<u8>>,
    pub piece_length: u32,
    pub piece_count: u32,
    pub total_length: u64,
    /// v1 piece hashes, 20 bytes each; empty for a v2-only torrent.
    pub v1_piece_hashes: Vec<[u8; 20]>,
    /// v2 hashes, one per piece (BEP 52): for a v2-only torrent, and for a
    /// hybrid whose `piece layers` came with it. Empty for v1, and for a
    /// hybrid from peers, which come without layers.
    pub v2_piece_hashes: Vec<Option<underpass_hash::V2Piece>>,
    /// The files in payload order. A hybrid's BEP 47 pad files are left out,
    /// and a v2-only torrent starts every file on a piece, so there may be a
    /// gap between one file's end and the next's offset.
    pub files: Vec<FileEntry>,
    /// Private flag: do not advertise this torrent in DHT/LSD.
    pub is_private: bool,
    /// Announce URL from the `announce` key, if any.
    pub announce: Option<String>,
    /// Announce tiers from `announce-list`, if any.
    pub announce_list: Vec<Vec<String>>,
    /// `creation date` epoch seconds, used for the file modification time
    /// (FR-33).
    pub creation_date: Option<i64>,
    /// Set when the torrent declares a web seed.
    pub has_web_seed: bool,
}

impl Torrent {
    /// Byte length of piece `index`. It is shorter only for the last piece;
    /// in a v2-only torrent, for the last piece of each file.
    pub fn piece_size(&self, index: u32) -> u32 {
        if self.compat == Compat::V2 {
            let start = u64::from(index) * u64::from(self.piece_length);
            return match self.file_of_offset(start) {
                Some(file) => {
                    let end = self.files[file].offset + self.files[file].length;
                    (end - start).min(u64::from(self.piece_length)) as u32
                }
                None => 0,
            };
        }
        if index + 1 == self.piece_count {
            let remainder = self.total_length % u64::from(self.piece_length);
            if remainder == 0 {
                self.piece_length
            } else {
                remainder as u32
            }
        } else {
            self.piece_length
        }
    }

    /// The piece that contains byte `offset`.
    pub fn piece_of_offset(&self, offset: u64) -> u32 {
        (offset / u64::from(self.piece_length)) as u32
    }

    /// The file entry that contains byte `offset` within the payload.
    pub fn file_of_offset(&self, offset: u64) -> Option<usize> {
        self.files
            .binary_search_by(|f| {
                if offset < f.offset {
                    std::cmp::Ordering::Greater
                } else if offset >= f.offset + f.length {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .ok()
    }

    /// True when a hybrid torrent's v1 hashes disagree with its v2 Merkle tree.
    /// Pure v1/v2 torrents are reconcilable by definition.
    pub fn is_hybrid_unreconcilable(&self) -> bool {
        self.compat == Compat::HybridUnreconcilable
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TorrentError {
    #[error("bencode error: {0}")]
    Bencode(#[from] bencode::Error),
    #[error("not a valid torrent: {0} is missing or invalid")]
    Invalid(&'static str),
    #[error("piece length {0} is outside the accepted range")]
    BadPieceLength(u64),
    #[error("declared total length disagrees with the file list")]
    LengthMismatch,
    #[error("torrent is empty: no files")]
    NoFiles,
    #[error("this hybrid torrent's v1 piece hashes do not match its v2 Merkle tree")]
    HybridUnreconcilable,
    #[error("this v2-only torrent has no piece layers: v2 magnet links are not supported yet")]
    V2WithoutLayers,
    #[error("this hybrid torrent's v1 and v2 file lists do not match")]
    HybridMismatch,
    #[error("piece count {0} is implausibly large")]
    TooManyPieces(u64),
    #[error("file name is not valid UTF-8")]
    NonUtf8Name,
    #[error("two files in this torrent would be saved to the same path: {0}")]
    PathCollision(String),
}

/// Largest accepted `.torrent` size. Real torrents are tens of KiB; a few
/// hundred KiB covers very large multi-file torrents while bounding the
/// allocation a hostile input can force (NFR-25).
pub const MAX_METADATA_BYTES: usize = 4 * 1024 * 1024;

/// Parse a `.torrent` file (FR-1).
///
/// A v1 torrent and a BEP 52 hybrid are accepted; a hybrid downloads through
/// its v1 half, and its v2 half is checked for shape: the `file tree` lists
/// the same files as the v1 list, each starting on a piece boundary, and
/// every `piece layers` entry hashes up to its file's `pieces root`. A
/// v2-only torrent is refused until v2 downloads exist (Â§1.3, A6).
pub fn parse_torrent(raw: &[u8]) -> Result<Torrent, TorrentError> {
    if raw.len() > MAX_METADATA_BYTES {
        return Err(TorrentError::Invalid("metadata exceeds the size limit"));
    }
    let top = bencode::decode_dict(raw)?;

    // The info hash is the SHA-1 of the exact bencoded bytes of the `info`
    // dictionary, so it must be computed over the original slice, not a
    // re-encoding. Locate its byte range by re-parsing to find the offset.
    let info_span = find_info_span(raw)
        .ok_or(TorrentError::Invalid("info dictionary"))?;
    let info_bytes = &raw[info_span.0..info_span.1];

    let info = top
        .dict("info")
        .ok_or(TorrentError::Invalid("info dictionary"))?;
    // BEP 52 marks a v2 info dictionary with "meta version" 2 and puts its
    // "file tree" inside it; the piece layers sit outside, at the top level.
    // A hybrid is one that also carries the v1 "pieces" and file list.
    let v2 = match info.int("meta version") {
        None => false,
        Some(2) => true,
        Some(_) => return Err(TorrentError::Invalid("meta version")),
    };
    let has_v1_hashes = info.contains_key("pieces");
    let compat = match (has_v1_hashes, v2) {
        (true, true) => Compat::Hybrid,
        (true, false) => Compat::V1,
        (false, true) => Compat::V2,
        (false, false) => return Err(TorrentError::Invalid("no piece hash list")),
    };
    let info_hash_v2 = v2.then(|| {
        let full: [u8; 32] = sha2::Sha256::digest(info_bytes).into();
        let mut short = [0u8; 20];
        short.copy_from_slice(&full[..20]);
        short
    });
    let info_hash: [u8; 20] = match (compat, info_hash_v2) {
        (Compat::V2, Some(v2)) => v2,
        _ => {
            let mut hasher = sha1::Sha1::default();
            sha1::Digest::update(&mut hasher, info_bytes);
            sha1::Digest::finalize(hasher).into()
        }
    };

    let piece_length = info
        .int("piece length")
        .ok_or(TorrentError::Invalid("piece length"))?;
    // BEP 3 requires 16 KiB..=32 MiB. BEP 52 also wants a power of two, so
    // that pieces line up with the Merkle tree's 16 KiB leaves.
    if !(16 * 1024..=32 * 1024 * 1024).contains(&piece_length)
        || (v2 && !(piece_length as u64).is_power_of_two())
    {
        return Err(TorrentError::BadPieceLength(piece_length as u64));
    }
    let piece_length = piece_length as u32;

    let tree = if v2 {
        let tree = info.dict("file tree").ok_or(TorrentError::Invalid("file tree"))?;
        Some(parse_file_tree(tree)?)
    } else {
        None
    };
    let (name, entries) = match (&tree, compat) {
        (Some(v2_files), Compat::V2) => (display_name(info)?, v2_entries(v2_files, piece_length)),
        _ => parse_v1_files(info)?,
    };
    // A v2-only torrent's last file has no pad after it: the payload ends
    // where the file does.
    let total_length: u64 = entries.iter().map(|e| e.length).sum();
    if total_length == 0 {
        return Err(TorrentError::NoFiles);
    }
    let piece_count = total_length.div_ceil(u64::from(piece_length));
    if piece_count > 500_000 {
        return Err(TorrentError::TooManyPieces(piece_count));
    }
    let v1_piece_hashes = if compat.has_v1() { parse_v1_hashes(info, piece_count)? } else { Vec::new() };

    let mut v2_piece_hashes = Vec::new();
    if let Some(v2_files) = &tree {
        if compat == Compat::Hybrid {
            check_hybrid(&entries, v2_files, info, piece_length)?;
        }
        // A .torrent carries "piece layers"; metadata fetched from peers is
        // the info dictionary alone, without them.
        match top.get("piece layers") {
            Some(Value::Dict(layers)) => {
                let layers = piece_layers(layers, v2_files, piece_length)?;
                v2_piece_hashes = v2_pieces(v2_files, &layers, &entries, piece_length, piece_count);
            }
            Some(_) => return Err(TorrentError::Invalid("piece layers")),
            // Without layers only a v2-only torrent whose every file fits in
            // one piece could be checked; one from peers waits for v2
            // magnets (A6b), the rest is refused.
            None if compat == Compat::V2 => return Err(TorrentError::V2WithoutLayers),
            None => {}
        }
    }

    check_distinct_paths(&entries)?;
    let files = place_files(entries, piece_length, compat != Compat::V1);

    let announce = top
        .bytes("announce")
        .map(|b| String::from_utf8_lossy(b).into_owned());
    let announce_list = parse_announce_list(&top);

    Ok(Torrent {
        info_hash,
        info_hash_v2,
        compat,
        name,
        from_file: true,
        metadata: Some(raw.to_vec()),
        piece_length,
        piece_count: piece_count as u32,
        total_length,
        v1_piece_hashes,
        v2_piece_hashes,
        files,
        is_private: info.int("private").unwrap_or(0) == 1,
        announce,
        announce_list,
        creation_date: top.int("creation date"),
        has_web_seed: top.contains_key("url-list"),
    })
}

/// A magnet link parsed into its component parts (FR-2).
#[derive(Debug, Clone, Default)]
pub struct Magnet {
    /// The hash the swarm is joined under: the `btih`, or for a link with
    /// only a `btmh` the truncated v2 hash, as for a v2-only torrent.
    pub info_hash: Option<[u8; 20]>,
    pub info_hash_v2: Option<[u8; 20]>,
    pub display_name: Option<String>,
    pub trackers: Vec<String>,
    pub web_seeds: Vec<String>,
    /// Peer addresses from `x.pe` (BEP 9 extension), if any.
    pub peers: Vec<String>,
}

impl Magnet {
    /// True when at least one info hash is present, which is the minimum for
    /// the link to identify a torrent.
    pub fn is_usable(&self) -> bool {
        self.info_hash.is_some() || self.info_hash_v2.is_some()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MagnetError {
    #[error("not a magnet link")]
    NotAMagnet,
    #[error("magnet link has no usable info hash")]
    NoInfoHash,
    #[error("magnet link field {0} is malformed")]
    BadField(&'static str),
    #[error("hex string is not a valid info hash length")]
    BadHashLength,
}

/// Parse a `magnet:` URI (FR-2, BEP 9 / BEP 53 hybrid form).
pub fn parse_magnet(uri: &str) -> Result<Magnet, MagnetError> {
    let query = uri
        .strip_prefix("magnet:")
        .or_else(|| uri.strip_prefix("MAGNET:"))
        .ok_or(MagnetError::NotAMagnet)?;
    // A magnet URI is "magnet:?xt=...", so the first parameter carries a
    // leading '?' that must be removed before the key is matched.
    let query = query.strip_prefix('?').unwrap_or(query);

    let mut magnet = Magnet::default();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').ok_or(MagnetError::BadField("parameter"))?;
        // Magnet values are percent-encoded. Only '+' and '%' matter here.
        let value = percent_decode(value);

        match key {
            "xt" => {
                // An exact-topic URN is "urn:btih:<40 hex>" (v1/hybrid) or
                // "urn:btmh:1220<64 hex>" (v2 per BEP 53), where the four
                // digits after btmh are the multihash prefix length and must be
                // part of the hex, not the delimiter.
                if let Some(hex) = value.strip_prefix("urn:btih:") {
                    magnet.info_hash = Some(parse_hex_exact::<20>(hex).ok_or(MagnetError::BadHashLength)?);
                } else if let Some(hex) = value.strip_prefix("urn:btmh:") {
                    // BEP 53 multihash: the payload is the 4-hex-digit
                    // multihash prefix followed by the hash. "1220" is
                    // sha2-256 with a 32-byte length, so 68 hex digits total.
                    // `strip_prefix`, not a split at byte 4: a split inside
                    // a multi-byte character would panic.
                    let Some(hash) = hex.strip_prefix("1220") else {
                        return Err(MagnetError::BadHashLength);
                    };
                    let full =
                        parse_hex_exact::<32>(hash).ok_or(MagnetError::BadHashLength)?;
                    // The client identifies v2 torrents by the first 20 bytes.
                    let mut short = [0u8; 20];
                    short.copy_from_slice(&full[..20]);
                    magnet.info_hash_v2 = Some(short);
                }
            }
            "dn" => magnet.display_name = Some(value),
            "tr" => magnet.trackers.push(value),
            "ws" => magnet.web_seeds.push(value),
            "x.pe" => magnet.peers.push(value),
            _ => {}
        }
    }

    if !magnet.is_usable() {
        return Err(MagnetError::NoInfoHash);
    }
    // A hybrid magnet resolves through its v1 "btih"; one with only a v2
    // "btmh" is joined under the truncated v2 hash (BEP 52), and its piece
    // layers are fetched after its metadata (FR-2).
    if magnet.info_hash.is_none() {
        magnet.info_hash = magnet.info_hash_v2;
    }
    Ok(magnet)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_hex_exact<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = (hex.as_bytes()[i * 2] as char).to_digit(16)?;
        let lo = (hex.as_bytes()[i * 2 + 1] as char).to_digit(16)?;
        *slot = (hi * 16 + lo) as u8;
    }
    Some(out)
}

/// One entry of the v1 file list, before offsets are assigned.
struct V1Entry {
    /// The path components as the torrent spells them, before sanitising,
    /// so a hybrid's two halves can be compared exactly.
    parts: Vec<String>,
    length: u64,
    /// A BEP 47 pad file: zeros that line the next file up with a piece.
    pad: bool,
}

/// The v1 layout: a "files" list, or one file named by "name" (BEP 3).
fn parse_v1_files(info: &Dict<'_>) -> Result<(String, Vec<V1Entry>), TorrentError> {
    let name = display_name(info)?;
    let Some(Value::List(list)) = info.get("files") else {
        let length = info
            .int("length")
            .ok_or(TorrentError::Invalid("single-file length"))?;
        if length < 0 {
            return Err(TorrentError::Invalid("single-file length"));
        }
        let raw_name = info.bytes("name.utf-8").or_else(|| info.bytes("name")).unwrap_or_default();
        let parts = vec![String::from_utf8_lossy(raw_name).into_owned()];
        return Ok((name, vec![V1Entry { parts, length: length as u64, pad: false }]));
    };
    let mut entries = Vec::with_capacity(list.len());
    for entry in list {
        let Value::Dict(d) = entry else {
            return Err(TorrentError::Invalid("files entry"));
        };
        let length = d.int("length").ok_or(TorrentError::Invalid("file length"))?;
        if length < 0 {
            return Err(TorrentError::Invalid("file length"));
        }
        let path = d.list("path").ok_or(TorrentError::Invalid("file path"))?;
        let mut parts = Vec::with_capacity(path.len());
        for part in path {
            let Value::Bytes(bytes) = part else {
                return Err(TorrentError::Invalid("file path component"));
            };
            parts.push(String::from_utf8_lossy(bytes).into_owned());
        }
        if parts.is_empty() {
            return Err(TorrentError::Invalid("file path"));
        }
        let pad = d.bytes("attr").is_some_and(|attr| attr.contains(&b'p'));
        entries.push(V1Entry { parts, length: length as u64, pad });
    }
    Ok((name, entries))
}

/// Give each file its offset and piece range, in list order. In a hybrid the
/// BEP 47 pad files are left out: they hold only zeros, are never created on
/// disk, and the piece store reads the gap they leave as zeros. A v1-only
/// torrent keeps them as files, as it always has, because the saved file
/// priorities of one added before are indexed by that list.
fn place_files(entries: Vec<V1Entry>, piece_length: u32, drop_pads: bool) -> Vec<FileEntry> {
    let piece_length = u64::from(piece_length);
    let mut files = Vec::with_capacity(entries.len());
    let mut offset = 0u64;
    for e in entries {
        let start = offset;
        offset += e.length;
        if drop_pads && e.pad {
            continue;
        }
        let last = if e.length == 0 { start } else { start + e.length - 1 };
        files.push(FileEntry {
            path: SafePath::sanitize(&e.parts.join("/")),
            length: e.length,
            offset: start,
            piece_start: (start / piece_length) as u32,
            piece_end: (last / piece_length) as u32,
        });
    }
    files
}

/// Refuse a file list in which two files land on one path once sanitised:
/// a repeated name, names that differ only in case (one file on Windows), or
/// a file where another entry needs a directory. Either would have two
/// files' pieces written over each other. BEP 47 pad files are left out:
/// they repeat by design and are never written.
fn check_distinct_paths(entries: &[V1Entry]) -> Result<(), TorrentError> {
    if entries.len() < 2 {
        return Ok(());
    }
    let mut seen_files = std::collections::HashSet::with_capacity(entries.len());
    let mut seen_dirs = std::collections::HashSet::new();
    for entry in entries.iter().filter(|e| !e.pad) {
        let path = SafePath::sanitize(&entry.parts.join("/"));
        let parts = path.components();
        let key: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
        let joined = key.join("/");
        if seen_dirs.contains(&joined) || !seen_files.insert(joined.clone()) {
            return Err(TorrentError::PathCollision(parts.join("/")));
        }
        for depth in 1..key.len() {
            let dir = key[..depth].join("/");
            if seen_files.contains(&dir) {
                return Err(TorrentError::PathCollision(parts[..depth].join("/")));
            }
            seen_dirs.insert(dir);
        }
    }
    Ok(())
}

/// A file whose piece layer a v2 torrent from peers still needs (BEP 52).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeededLayer {
    /// The file's `pieces root`, which the layer must hash up to.
    pub root: [u8; 32],
    /// How many pieces, so how many hashes, the layer has.
    pub pieces: u32,
}

/// The piece layers metadata without them needs before it can be checked:
/// one for each file longer than a piece, with the piece length. `raw` is a
/// `.torrent`, or the info dictionary wrapped as one (`d4:info...e`).
pub fn needed_layers(raw: &[u8]) -> Result<(u32, Vec<NeededLayer>), TorrentError> {
    let top = bencode::decode_dict(raw)?;
    let info = top.dict("info").ok_or(TorrentError::Invalid("info dictionary"))?;
    let piece_length = info.int("piece length").ok_or(TorrentError::Invalid("piece length"))?;
    if !(16 * 1024..=32 * 1024 * 1024).contains(&piece_length) {
        return Err(TorrentError::BadPieceLength(piece_length as u64));
    }
    let tree = info.dict("file tree").ok_or(TorrentError::Invalid("file tree"))?;
    let pl = piece_length as u64;
    let needed = parse_file_tree(tree)?
        .into_iter()
        .filter(|f| f.length > pl)
        .filter_map(|f| Some(NeededLayer { root: f.root?, pieces: f.length.div_ceil(pl) as u32 }))
        .collect();
    Ok((piece_length as u32, needed))
}

/// The truncated SHA-256 of `raw`'s info dictionary: a v2 torrent's swarm
/// hash (BEP 52), computed over the exact bytes as the SHA-1 is.
pub fn v2_info_hash(raw: &[u8]) -> Option<[u8; 20]> {
    let (start, end) = find_info_span(raw)?;
    let full: [u8; 32] = sha2::Sha256::digest(&raw[start..end]).into();
    let mut short = [0u8; 20];
    short.copy_from_slice(&full[..20]);
    Some(short)
}

/// `raw` with a top-level `piece layers` dictionary added, so metadata from
/// peers becomes a whole v2 `.torrent` (BEP 52). The info bytes, and so the
/// info hash, are untouched: the key goes in just before the closing `e`,
/// which keeps the keys sorted because no other key sorts after it.
pub fn with_piece_layers(raw: &[u8], layers: &[([u8; 32], Vec<[u8; 32]>)]) -> Result<Vec<u8>, TorrentError> {
    let top = bencode::decode_dict(raw)?;
    if top.iter().any(|(key, _)| key >= b"piece layers".as_slice()) {
        return Err(TorrentError::Invalid("piece layers"));
    }
    let mut sorted: Vec<&([u8; 32], Vec<[u8; 32]>)> = layers.iter().collect();
    sorted.sort_by_key(|(root, _)| *root);
    let mut dict = b"12:piece layersd".to_vec();
    for (root, layer) in sorted {
        dict.extend_from_slice(b"32:");
        dict.extend_from_slice(root);
        dict.extend_from_slice(format!("{}:", layer.len() * 32).as_bytes());
        for hash in layer {
            dict.extend_from_slice(hash);
        }
    }
    dict.push(b'e');
    let mut out = raw[..raw.len() - 1].to_vec();
    out.extend_from_slice(&dict);
    out.push(b'e');
    Ok(out)
}

/// One file of a BEP 52 "file tree".
struct V2File {
    parts: Vec<String>,
    length: u64,
    /// The root of the file's Merkle tree; absent for an empty file.
    root: Option<[u8; 32]>,
}

/// Walk a BEP 52 "file tree": nested dictionaries keyed by path component,
/// where a file is the key "" mapping to `{length, pieces root}`. Files come
/// out in key order, which is the order a hybrid's v1 list follows.
fn parse_file_tree(tree: &Dict<'_>) -> Result<Vec<V2File>, TorrentError> {
    fn walk(node: &Dict<'_>, prefix: &mut Vec<String>, out: &mut Vec<V2File>) -> Result<(), TorrentError> {
        for (key, value) in node.iter() {
            let Value::Dict(child) = value else {
                return Err(TorrentError::Invalid("file tree node"));
            };
            if key.is_empty() {
                // A file: "" must be the node's only key, and the node is
                // reached through at least one name.
                if node.len() != 1 || prefix.is_empty() {
                    return Err(TorrentError::Invalid("file tree entry"));
                }
                let length = child.int("length").ok_or(TorrentError::Invalid("file length"))?;
                if length < 0 {
                    return Err(TorrentError::Invalid("file length"));
                }
                let root = match child.bytes("pieces root") {
                    Some(r) => Some(<[u8; 32]>::try_from(r).map_err(|_| TorrentError::Invalid("pieces root"))?),
                    None => None,
                };
                if (length > 0) != root.is_some() {
                    return Err(TorrentError::Invalid("pieces root"));
                }
                out.push(V2File { parts: prefix.clone(), length: length as u64, root });
                continue;
            }
            prefix.push(String::from_utf8_lossy(key).into_owned());
            walk(child, prefix, out)?;
            prefix.pop();
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(tree, &mut Vec::new(), &mut files)?;
    if files.is_empty() {
        return Err(TorrentError::NoFiles);
    }
    Ok(files)
}

/// Check that a hybrid's two halves describe one layout (BEP 52): the v1
/// files other than pad files are the v2 files, in order, with the same
/// paths and lengths, and each file that holds data starts on a piece.
fn check_hybrid(
    entries: &[V1Entry],
    v2_files: &[V2File],
    info: &Dict<'_>,
    piece_length: u32,
) -> Result<(), TorrentError> {
    let single = !info.contains_key("files");
    let mut v1 = Vec::with_capacity(v2_files.len());
    let mut offset = 0u64;
    for e in entries {
        if !e.pad {
            if e.length > 0 && !offset.is_multiple_of(u64::from(piece_length)) {
                return Err(TorrentError::HybridMismatch);
            }
            v1.push(e);
        }
        offset += e.length;
    }
    let same = v1.len() == v2_files.len()
        && v1.iter().zip(v2_files).all(|(a, b)| {
            a.length == b.length
                && if single {
                    // A single-file hybrid's tree holds one file named as
                    // the torrent is.
                    b.parts.len() == 1 && b.parts[0] == a.parts[0]
                } else {
                    a.parts == b.parts
                }
        });
    if same {
        Ok(())
    } else {
        Err(TorrentError::HybridMismatch)
    }
}

/// Read the top-level "piece layers": each file longer than one piece has a
/// layer, one 32-byte hash per piece, that hashes up to its `pieces root`
/// (BEP 52). A file of one piece or less has none; its data is checked
/// against its root. Returns each file's layer, in file order.
fn piece_layers(
    layers: &Dict<'_>,
    v2_files: &[V2File],
    piece_length: u32,
) -> Result<Vec<Option<Vec<[u8; 32]>>>, TorrentError> {
    let mut out = Vec::with_capacity(v2_files.len());
    for file in v2_files {
        let Some(root) = file.root else {
            out.push(None);
            continue;
        };
        if file.length <= u64::from(piece_length) {
            out.push(None);
            continue;
        }
        let layer = layers
            .iter()
            .find(|(key, _)| *key == root.as_slice())
            .and_then(|(_, v)| match v {
                Value::Bytes(b) => Some(b.as_ref()),
                _ => None,
            })
            .ok_or(TorrentError::Invalid("piece layers"))?;
        let pieces = file.length.div_ceil(u64::from(piece_length)) as usize;
        if layer.len() != pieces * 32 {
            return Err(TorrentError::Invalid("piece layers length"));
        }
        let (hashes, _) = layer.as_chunks::<32>();
        if underpass_hash::root_from_layer(piece_length, hashes) != root {
            return Err(TorrentError::Invalid("piece layers root"));
        }
        out.push(Some(hashes.to_vec()));
    }
    Ok(out)
}

/// A v2-only torrent's files as a v1-style list: each file followed by a pad
/// entry up to the next piece, so the layout is a hybrid's (BEP 52: every
/// file starts on a piece). The pads are dropped by [`place_files`].
fn v2_entries(v2_files: &[V2File], piece_length: u32) -> Vec<V1Entry> {
    let piece_length = u64::from(piece_length);
    let mut entries = Vec::with_capacity(v2_files.len() * 2);
    for (i, file) in v2_files.iter().enumerate() {
        entries.push(V1Entry { parts: file.parts.clone(), length: file.length, pad: false });
        let tail = file.length % piece_length;
        if tail != 0 && i + 1 < v2_files.len() {
            entries.push(V1Entry { parts: vec![".pad".into()], length: piece_length - tail, pad: true });
        }
    }
    entries
}

/// Each piece's v2 hash: a file longer than a piece has one layer hash per
/// piece, a shorter file its root. `entries` gives each file's offset; a
/// piece no file reaches has none.
fn v2_pieces(
    v2_files: &[V2File],
    layers: &[Option<Vec<[u8; 32]>>],
    entries: &[V1Entry],
    piece_length: u32,
    piece_count: u64,
) -> Vec<Option<underpass_hash::V2Piece>> {
    let pl = u64::from(piece_length);
    let mut out = vec![None; piece_count as usize];
    let mut offset = 0u64;
    let mut file = 0;
    for entry in entries {
        let start = offset;
        offset += entry.length;
        if entry.pad {
            continue;
        }
        let (Some(v2), Some(layer)) = (v2_files.get(file), layers.get(file)) else { break };
        file += 1;
        let Some(root) = v2.root else { continue };
        let first = (start / pl) as usize;
        match layer {
            Some(layer) => {
                for (i, hash) in layer.iter().enumerate() {
                    let length = (v2.length - i as u64 * pl).min(pl) as u32;
                    if let Some(slot) = out.get_mut(first + i) {
                        *slot = Some(underpass_hash::V2Piece { root: *hash, whole_file: false, length });
                    }
                }
            }
            None => {
                if let Some(slot) = out.get_mut(first) {
                    *slot = Some(underpass_hash::V2Piece { root, whole_file: true, length: v2.length as u32 });
                }
            }
        }
    }
    out
}

fn display_name(info: &Dict<'_>) -> Result<String, TorrentError> {
    let raw = info.bytes("name.utf-8").or_else(|| info.bytes("name"));
    let bytes = raw.ok_or(TorrentError::Invalid("name"))?;
    let text = String::from_utf8_lossy(bytes);
    let safe = SafePath::sanitize(&text);
    Ok(safe.file_name().to_string())
}

fn parse_v1_hashes(info: &Dict<'_>, piece_count: u64) -> Result<Vec<[u8; 20]>, TorrentError> {
    let raw = info.bytes("pieces").ok_or(TorrentError::Invalid("pieces"))?;
    if raw.len() != piece_count as usize * 20 {
        return Err(TorrentError::Invalid("pieces length"));
    }
    // The length check above guarantees as_chunks yields piece_count items
    // with no remainder.
    let (chunks, remainder) = raw.as_chunks::<20>();
    debug_assert!(remainder.is_empty());
    Ok(chunks.to_vec())
}

fn parse_announce_list(top: &Dict<'_>) -> Vec<Vec<String>> {
    let Some(tiers) = top.list("announce-list") else {
        return Vec::new();
    };
    tiers
        .iter()
        .filter_map(|tier| match tier {
            Value::List(urls) => Some(
                urls.iter()
                    .filter_map(|u| match u {
                        Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .filter(|t| !t.is_empty())
        .collect()
}

/// Locate the exact byte span of the `info` dictionary inside a bencoded
/// `.torrent`, so the info hash can be computed over the original bytes.
fn find_info_span(raw: &[u8]) -> Option<(usize, usize)> {
    // Top level is a dict; scan its keys in order and record the value span.
    if raw.first() != Some(&b'd') {
        return None;
    }
    let mut pos = 1usize;
    loop {
        let b = *raw.get(pos)?;
        match b {
            b'e' => return None,
            b'0'..=b'9' => {
                let colon = raw[pos..].iter().position(|&c| c == b':')? + pos;
                let len: usize = std::str::from_utf8(&raw[pos..colon]).ok()?.parse().ok()?;
                let key_start = colon + 1;
                let key_end = key_start.checked_add(len)?;
                let value_start = key_end;
                let (value_end, next) = value_span(raw, value_start)?;
                if &raw[key_start..key_end] == b"info" {
                    return Some((value_start, value_end));
                }
                pos = next;
            }
            _ => return None,
        }
    }
}

/// Return the end offset of the value starting at `start`, and the position
/// just past it.
fn value_span(raw: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut pos = start;
    match *raw.get(pos)? {
        b'i' => {
            let end = raw[pos..].iter().position(|&c| c == b'e')? + pos;
            Some((end + 1, end + 1))
        }
        b'l' | b'd' => {
            let mut depth = 0usize;
            while pos < raw.len() {
                match raw[pos] {
                    b'i' => {
                        let end = raw[pos..].iter().position(|&c| c == b'e')? + pos;
                        pos = end + 1;
                        continue;
                    }
                    b'0'..=b'9' => {
                        let colon = raw[pos..].iter().position(|&c| c == b':')? + pos;
                        let len: usize = std::str::from_utf8(&raw[pos..colon]).ok()?.parse().ok()?;
                        pos = colon + 1 + len;
                        continue;
                    }
                    b'l' | b'd' => depth += 1,
                    b'e' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some((pos + 1, pos + 1));
                        }
                    }
                    _ => return None,
                }
                pos += 1;
            }
            None
        }
        b'0'..=b'9' => {
            let colon = raw[pos..].iter().position(|&c| c == b':')? + pos;
            let len: usize = std::str::from_utf8(&raw[pos..colon]).ok()?.parse().ok()?;
            let end = colon + 1 + len;
            Some((end, end))
        }
        _ => None,
    }
}

/// Recompute the v1 info hash from stored bytes, for tests and for the store's
/// integrity check.
pub fn info_hash_of(raw: &[u8]) -> Option<[u8; 20]> {
    let (start, end) = find_info_span(raw)?;
    let mut h = sha1::Sha1::default();
    sha1::Digest::update(&mut h, &raw[start..end]);
    Some(sha1::Digest::finalize(h).into())
}

/// A stable, sorted view of a torrent's trackers, used to match the same
/// torrent arriving from two sources.
pub fn tracker_set(t: &Torrent) -> BTreeMap<String, usize> {
    let mut set = BTreeMap::new();
    if let Some(ref a) = t.announce {
        *set.entry(a.clone()).or_insert(0) += 1;
    }
    for tier in &t.announce_list {
        for url in tier {
            *set.entry(url.clone()).or_insert(0) += 1;
        }
    }
    set
}
