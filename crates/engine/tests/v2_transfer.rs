//! A v2-only torrent (BEP 52) moves from one real session to another.
//!
//! The torrent is encoded here, parsed by the real parser, and laid out the
//! way the host lays one out: every file on a piece, each file's last piece
//! short. The seeder serves it over loopback; the leecher downloads every
//! piece, checks each against its Merkle hash, and ends with the same files.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use underpass_core::{parse_torrent, Compat, Torrent};
use underpass_disk::{FileSpec, Geometry, PieceStore};
use underpass_engine::{Session, SessionConfig, TorrentEngine};

const PIECE_LEN: u32 = 64 * 1024;

/// Several pieces, a file ending mid-piece, and a file of less than a piece.
const FILES: &[(&str, usize)] = &[("a.bin", 300_000), ("b.bin", 70_000), ("c.bin", 1_000)];

fn content(index: usize, len: usize) -> Vec<u8> {
    (0..len as u32).map(|i| (i.wrapping_mul(2654435761) >> (11 + index)) as u8).collect()
}

/// Just enough bencode for a torrent: keys sorted, as BEP 3 wants.
enum B {
    I(i64),
    S(Vec<u8>),
    D(BTreeMap<Vec<u8>, B>),
}

impl B {
    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            B::I(i) => out.extend_from_slice(format!("i{i}e").as_bytes()),
            B::S(s) => {
                out.extend_from_slice(format!("{}:", s.len()).as_bytes());
                out.extend_from_slice(s);
            }
            B::D(d) => {
                out.push(b'd');
                for (k, v) in d {
                    B::S(k.clone()).encode(out);
                    v.encode(out);
                }
                out.push(b'e');
            }
        }
    }
}

fn dict(entries: Vec<(&str, B)>) -> B {
    B::D(entries.into_iter().map(|(k, v)| (k.as_bytes().to_vec(), v)).collect())
}

/// A v2-only `.torrent` for `files`, with piece layers.
fn v2_torrent(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut tree = BTreeMap::new();
    let mut layers = BTreeMap::new();
    for (name, data) in files {
        let root = underpass_hash::file_root(data);
        if data.len() > PIECE_LEN as usize {
            let layer: Vec<u8> =
                data.chunks(PIECE_LEN as usize).flat_map(|p| underpass_hash::piece_layer_hash(PIECE_LEN, p)).collect();
            layers.insert(root.to_vec(), B::S(layer));
        }
        let leaf = dict(vec![("length", B::I(data.len() as i64)), ("pieces root", B::S(root.to_vec()))]);
        tree.insert(name.as_bytes().to_vec(), B::D(BTreeMap::from([(Vec::new(), leaf)])));
    }
    let info = dict(vec![
        ("file tree", B::D(tree)),
        ("meta version", B::I(2)),
        ("name", B::S(b"set".to_vec())),
        ("piece length", B::I(i64::from(PIECE_LEN))),
    ]);
    let mut out = Vec::new();
    dict(vec![("info", info), ("piece layers", B::D(layers))]).encode(&mut out);
    out
}

/// The layout the host gives a parsed torrent (`host::torrent::geometry_of`).
fn geometry_of(t: &Torrent) -> Geometry {
    let files = t
        .files
        .iter()
        .map(|f| FileSpec { relative: f.path.components().iter().collect(), length: f.length, offset: f.offset })
        .collect();
    Geometry::new(t.piece_length, t.total_length, files).aligned()
}

fn scratch(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("underpass-v2-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn session_for(dir: &std::path::Path, t: &Torrent, peer: u8) -> (Session, Arc<PieceStore>) {
    let geometry = geometry_of(t);
    let store = Arc::new(PieceStore::new(dir.to_path_buf(), geometry.clone()).unwrap());
    let engine = TorrentEngine::new(store.clone(), &geometry, t.info_hash, t.v1_piece_hashes.clone(), [0xAA; 20])
        .with_v2_hashes(t.v2_piece_hashes.clone());
    let session = Session::new(engine, SessionConfig { listen_port: 0, ..Default::default() }, [peer; 20]);
    (session, store)
}

/// Piece `index`'s bytes: a slice of the one file it lies in.
fn piece_data<'a>(t: &Torrent, files: &'a [(String, Vec<u8>)], index: u32) -> &'a [u8] {
    let start = u64::from(index) * u64::from(t.piece_length);
    let file = t.file_of_offset(start).expect("every piece lies in a file");
    let from = (start - t.files[file].offset) as usize;
    &files[file].1[from..from + t.piece_size(index) as usize]
}

#[test]
fn a_v2_only_torrent_downloads_from_a_local_seed() {
    let files: Vec<(String, Vec<u8>)> =
        FILES.iter().enumerate().map(|(i, (name, len))| (name.to_string(), content(i, *len))).collect();
    let t = parse_torrent(&v2_torrent(&files)).unwrap();
    assert_eq!(t.compat, Compat::V2);
    // 300 000 bytes are five pieces, 70 000 two, 1 000 one.
    assert_eq!(t.piece_count, 8);

    // The seeder checks and stores every piece, then listens.
    let seed_dir = scratch("seed");
    let (mut seeder, seed_store) = session_for(&seed_dir, &t, 0xB1);
    for piece in 0..t.piece_count {
        seeder.engine.route_block(piece, 0, piece_data(&t, &files, piece));
        assert!(seeder.engine.has_piece(piece), "the seeder verified piece {piece} against its v2 hash");
    }
    let port = seeder.start_listening().expect("the seeder binds a port");

    // A piece of the wrong bytes is refused, as a v1 piece would be.
    let check_dir = scratch("check");
    let (mut checker, check_store) = session_for(&check_dir, &t, 0xB2);
    let mut wrong = piece_data(&t, &files, 6).to_vec();
    wrong[0] ^= 1;
    checker.engine.route_block(6, 0, &wrong);
    assert!(!checker.engine.has_piece(6), "a corrupt piece fails its Merkle hash");
    check_store.close_all();

    let dl_dir = scratch("dl");
    let (mut leecher, dl_store) = session_for(&dl_dir, &t, 0xB3);
    leecher.add_known_peer(format!("127.0.0.1:{port}").parse::<SocketAddr>().unwrap());

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let seeder_thread = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::time::Instant::now() < deadline && !flag.load(std::sync::atomic::Ordering::Relaxed) {
            seeder.tick(Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(2));
        }
        seeder.engine.counters().uploaded
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline && !leecher.engine.is_complete() {
        leecher.tick(Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let uploaded = seeder_thread.join().unwrap();

    assert!(
        leecher.engine.is_complete(),
        "the leecher finished: {} of {} pieces",
        leecher.engine.completed_pieces(),
        t.piece_count
    );
    // Only the files' bytes moved: no piece ran into the gap after a file.
    let total: u64 = files.iter().map(|(_, d)| d.len() as u64).sum();
    assert_eq!(uploaded, total, "the seeder sent each file's bytes once");
    leecher.close_all();
    dl_store.close_all();
    for (name, data) in &files {
        let got = std::fs::read(dl_dir.join(name)).unwrap();
        assert_eq!(got.len(), data.len(), "{name} has its own length");
        assert!(got == *data, "{name} holds the seeder's bytes");
    }
    // A re-check of the finished download passes against the v2 hashes.
    let presence = vec![true; t.piece_count as usize];
    let bad = underpass_disk::reverify(&dl_store, &presence, leecher.engine.hashes()).unwrap();
    assert!(bad.is_empty(), "pieces {bad:?} failed a re-check");

    seed_store.close_all();
    let _ = std::fs::remove_dir_all(&seed_dir);
    let _ = std::fs::remove_dir_all(&dl_dir);
    let _ = std::fs::remove_dir_all(&check_dir);
}

#[test]
fn a_hybrid_piece_whose_halves_disagree_flags_the_torrent() {
    // FR-3: the data matches the v1 hash, so it is kept, but the v2 tree
    // says otherwise. The engine flags the torrent; the host stops it.
    let data = content(0, 40_000);
    let dir = scratch("unreconcilable");
    let geometry = Geometry::new(PIECE_LEN, 40_000, vec![FileSpec { relative: "a.bin".into(), length: 40_000, offset: 0 }]);
    let store = Arc::new(PieceStore::new(dir.clone(), geometry.clone()).unwrap());
    let wrong = underpass_hash::V2Piece { root: [7; 32], whole_file: true, length: 40_000 };
    let mut engine = TorrentEngine::new(store.clone(), &geometry, [0x55; 20], vec![underpass_hash::hash_piece_v1(&data)], [0xAA; 20])
        .with_v2_hashes(vec![Some(wrong)]);
    assert!(!engine.is_unreconcilable());
    engine.route_block(0, 0, &data);
    assert!(engine.has_piece(0), "the v1 half accepts the piece");
    assert!(engine.is_unreconcilable(), "the v2 half's disagreement is reported");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Serve `info` over `ut_metadata` from `seeder`'s queued extension messages,
/// as the host's `metadata_reply` does.
fn answer_metadata(seeder: &mut Session, info: &[u8]) {
    use underpass_wire::metadata;
    while let Some((peer, id, payload)) = seeder.engine.take_extension() {
        if id != metadata::UT_METADATA_ID {
            continue;
        }
        if let Ok(metadata::Message::Request { piece }) = metadata::decode(&payload) {
            let reply = match metadata::piece_range(info.len() as u32, piece) {
                Some((start, end)) => metadata::encode_data(piece, info.len() as u32, &info[start..end]),
                None => metadata::encode_reject(piece),
            };
            seeder.send_extension(peer, metadata::UT_METADATA_ID, reply);
        }
    }
}

#[test]
fn a_v2_magnet_fetches_its_metadata_and_layers_then_downloads() {
    let files: Vec<(String, Vec<u8>)> =
        FILES.iter().enumerate().map(|(i, (name, len))| (name.to_string(), content(i, *len))).collect();
    let raw = v2_torrent(&files);
    let t = parse_torrent(&raw).unwrap();
    let info = raw[underpass_wire::metadata::info_dict_range(&raw).unwrap()].to_vec();

    // A seeder that holds everything, offers the metadata and answers hash
    // requests from its files' trees.
    let seed_dir = scratch("magnet-seed");
    let (mut seeder, seed_store) = session_for(&seed_dir, &t, 0xC1);
    for piece in 0..t.piece_count {
        seeder.engine.route_block(piece, 0, piece_data(&t, &files, piece));
    }
    seeder.set_metadata_size(Some(info.len() as u32));
    let port = seeder.start_listening().unwrap();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    let seed_info = info.clone();
    let seeder_thread = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(40);
        while std::time::Instant::now() < deadline && !flag.load(std::sync::atomic::Ordering::Relaxed) {
            seeder.tick(Duration::from_millis(5));
            answer_metadata(&mut seeder, &seed_info);
            std::thread::sleep(Duration::from_millis(2));
        }
        seeder.close_all();
    });

    // The magnet: only the truncated v2 hash, as a btmh-only link gives.
    let magnet = underpass_core::torrent::parse_magnet(&format!(
        "magnet:?xt=urn:btmh:1220{}",
        {
            use sha2::Digest as _;
            sha2::Sha256::digest(&info).iter().map(|b| format!("{b:02x}")).collect::<String>()
        }
    ))
    .unwrap();
    assert_eq!(magnet.info_hash, Some(t.info_hash));
    let magnet_dir = scratch("magnet");
    let empty = Geometry::new(16 * 1024, 0, vec![FileSpec { relative: "pending".into(), length: 0, offset: 0 }]);
    let store = Arc::new(PieceStore::new(magnet_dir.clone(), empty.clone()).unwrap());
    let engine = TorrentEngine::new(store, &empty, magnet.info_hash.unwrap(), Vec::new(), [0xAA; 20]);
    let mut fetcher = Session::new(engine, SessionConfig { listen_port: 0, ..Default::default() }, [0xC2; 20]);
    fetcher.add_known_peer(addr);

    let mut metadata = underpass_engine::MetadataExchange::new();
    let mut pending: Option<(Vec<u8>, underpass_engine::LayerExchange)> = None;
    let mut whole: Option<Torrent> = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while whole.is_none() && std::time::Instant::now() < deadline {
        fetcher.tick(Duration::from_millis(5));
        while let Some((_, id, payload)) = fetcher.engine.take_extension() {
            if id != underpass_wire::metadata::UT_METADATA_ID || pending.is_some() {
                continue;
            }
            match metadata.on_message(&payload) {
                underpass_engine::MetadataStep::NeedsLayers { wrapped, info_hash_v2, piece_length, needed } => {
                    assert_eq!(info_hash_v2, t.info_hash, "the metadata is the magnet's");
                    assert_eq!(needed.len(), 2, "a.bin and b.bin need layers; c.bin fits in a piece");
                    pending = Some((wrapped, underpass_engine::LayerExchange::new(piece_length, needed)));
                }
                underpass_engine::MetadataStep::Complete(_) => panic!("v2 metadata from peers has no layers"),
                _ => {}
            }
        }
        match &mut pending {
            None => {
                let peers = fetcher.metadata_peers();
                if metadata.total() == 0 {
                    if let Some((_, _, Some(size))) = peers.first().copied() {
                        metadata = underpass_engine::MetadataExchange::with_size(size).unwrap();
                    }
                }
                if let Some(&(peer, ext, _)) = peers.first() {
                    while let Some(piece) = metadata.next_request() {
                        metadata.mark_requested(piece, peer);
                        fetcher.send_extension(peer, ext, underpass_wire::metadata::encode_request(piece));
                    }
                }
            }
            Some((wrapped, layers)) => {
                while let Some((peer, reply)) = fetcher.engine.take_hash_reply() {
                    let step = layers.on_reply(peer, &reply);
                    assert!(!matches!(step, underpass_engine::LayerStep::FileFailed { .. }), "the seeder's layer is right");
                }
                for (peer, span) in layers.requests(&fetcher.engine.v2_peers(), std::time::Instant::now()) {
                    fetcher.send_message(peer, underpass_wire::Message::HashRequest(span));
                }
                if layers.is_complete() {
                    let raw = underpass_core::torrent::with_piece_layers(wrapped, &layers.layers()).unwrap();
                    whole = Some(parse_torrent(&raw).unwrap());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    fetcher.close_all();
    let whole = whole.expect("the metadata and every piece layer arrived");
    assert_eq!(whole.info_hash, t.info_hash);
    assert_eq!(whole.v2_piece_hashes, t.v2_piece_hashes, "the fetched layers are the torrent's");

    // Made whole, it downloads as a v2 .torrent does.
    let dl_dir = scratch("magnet-dl");
    let (mut leecher, dl_store) = session_for(&dl_dir, &whole, 0xC3);
    leecher.add_known_peer(addr);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline && !leecher.engine.is_complete() {
        leecher.tick(Duration::from_millis(5));
        std::thread::sleep(Duration::from_millis(2));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    seeder_thread.join().unwrap();
    assert!(leecher.engine.is_complete(), "{} of {} pieces", leecher.engine.completed_pieces(), whole.piece_count);
    leecher.close_all();
    dl_store.close_all();
    for (name, data) in &files {
        assert!(std::fs::read(dl_dir.join(name)).unwrap() == *data, "{name} holds the seeder's bytes");
    }
    seed_store.close_all();
    for dir in [&seed_dir, &magnet_dir, &dl_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_hybrid_is_reached_and_reaches_peers_in_its_v2_swarm() {
    // The seeder stands for a hybrid: known by its v1 hash, and in the v2
    // swarm as well. Each leecher knows only the v2 hash, as a v2-only
    // client holding the same torrent would.
    let files: Vec<(String, Vec<u8>)> =
        FILES.iter().enumerate().map(|(i, (name, len))| (name.to_string(), content(i, *len))).collect();
    let t = parse_torrent(&v2_torrent(&files)).unwrap();
    let v1_hash = [0x5A; 20];
    let seed_dir = scratch("hybrid-seed");
    let geometry = geometry_of(&t);
    let seed_store = Arc::new(PieceStore::new(seed_dir.clone(), geometry.clone()).unwrap());
    let engine = TorrentEngine::new(seed_store.clone(), &geometry, v1_hash, t.v1_piece_hashes.clone(), [0xAA; 20])
        .with_v2_hashes(t.v2_piece_hashes.clone());
    let mut seeder = Session::new(engine, SessionConfig { listen_port: 0, ..Default::default() }, [0xD1; 20]);
    seeder.set_v2_swarm(Some(t.info_hash));
    assert!(seeder.serves(v1_hash) && seeder.serves(t.info_hash) && !seeder.serves([0; 20]));
    for piece in 0..t.piece_count {
        seeder.engine.route_block(piece, 0, piece_data(&t, &files, piece));
    }
    let port = seeder.start_listening().unwrap();
    let seed_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    // One leecher dials in naming the v2 hash; the other is dialled, and
    // only answers a handshake that names it.
    let in_dir = scratch("hybrid-in");
    let (mut inbound, in_store) = session_for(&in_dir, &t, 0xD2);
    inbound.add_known_peer(seed_addr);
    let out_dir = scratch("hybrid-out");
    let (mut outbound, out_store) = session_for(&out_dir, &t, 0xD3);
    let out_port = outbound.start_listening().unwrap();
    seeder.add_known_v2_peer(format!("127.0.0.1:{out_port}").parse().unwrap());

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline && !(inbound.engine.is_complete() && outbound.engine.is_complete()) {
        for s in [&mut seeder, &mut inbound, &mut outbound] {
            s.tick(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(inbound.engine.is_complete(), "the hybrid took a peer naming its v2 hash");
    assert!(outbound.engine.is_complete(), "the hybrid dialled a v2 peer under its v2 hash");
    for s in [&mut seeder, &mut inbound, &mut outbound] {
        s.close_all();
    }
    for store in [&seed_store, &in_store, &out_store] {
        store.close_all();
    }
    for (name, data) in &files {
        for dir in [&in_dir, &out_dir] {
            assert!(std::fs::read(dir.join(name)).unwrap() == *data, "{name}");
        }
    }
    for dir in [&seed_dir, &in_dir, &out_dir] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
