//! Store tests: schema creation, torrent round-trips, piece state, peers, and
//! settings (FR-28, FR-30, FR-31, NFR-21, NFR-22).

use underpass_core::torrent::parse_torrent;
use underpass_core::{PeerAddr, PeerSource, TorrentState};
use underpass_store::Store;
use std::net::Ipv4Addr;

/// A small but real single-file v1 torrent with genuine piece hashes.
fn sample_torrent(piece_count: usize, piece_len: usize) -> Vec<u8> {
    use sha1::Digest as _;
    let total = piece_count * piece_len;
    let payload: Vec<u8> = (0..total as u32).map(|i| (i % 251) as u8).collect();

    let mut pieces = Vec::new();
    for chunk in payload.chunks(piece_len) {
        let mut h = sha1::Sha1::new();
        sha1::Digest::update(&mut h, chunk);
        let out: [u8; 20] = sha1::Digest::finalize(h).into();
        pieces.extend_from_slice(&out);
    }

    let mut info = Vec::new();
    info.push(b'd');
    info.extend_from_slice(b"6:lengthi");
    info.extend_from_slice(total.to_string().as_bytes());
    info.extend_from_slice(b"e4:name5:file1");
    info.extend_from_slice(b"12:piece lengthi");
    info.extend_from_slice(piece_len.to_string().as_bytes());
    info.extend_from_slice(b"e6:pieces");
    info.extend_from_slice(pieces.len().to_string().as_bytes());
    info.push(b':');
    info.extend_from_slice(&pieces);
    info.push(b'e');

    let mut out = Vec::new();
    out.push(b'd');
    out.extend_from_slice(b"4:info");
    out.extend_from_slice(&info);
    out.push(b'e');
    out
}

#[test]
fn schema_is_created() {
    let s = Store::open_in_memory().unwrap();
    // Every table in REQUIREMENTS.md §5.1 must exist.
    let mut stmt = s
        .connection()
        .prepare("SELECT name FROM sqlite_master WHERE type='table'")
        .unwrap();
    let names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    for t in ["torrent", "file", "piece", "peer", "setting"] {
        assert!(names.contains(&t.to_string()), "missing table {t}");
    }
}

#[test]
fn file_priorities_default_to_normal_and_enabling_a_file_clears_its_piece_rows() {
    use underpass_core::FilePriority::{DoNotDownload, High, Normal};

    let store = Store::open_in_memory().unwrap();
    let torrent = parse_torrent(&sample_torrent(3, 16_384)).unwrap();
    let id = store.add_torrent(&torrent, "downloads").unwrap();
    assert_eq!(store.file_priorities(id, 1).unwrap(), [Normal]);

    store.set_piece_presence(id, &[true, true, true]).unwrap();
    store.set_file_priority(id, 0, DoNotDownload, 0..0).unwrap();
    assert_eq!(store.file_priorities(id, 1).unwrap(), [DoNotDownload]);
    assert_eq!(store.piece_presence(id).unwrap(), [true, true, true]);

    let invalidate = 1..2;
    assert!(store
        .set_file_priorities(id, &[0, 1], High, std::slice::from_ref(&invalidate))
        .is_err());
    assert_eq!(store.file_priorities(id, 1).unwrap(), [DoNotDownload]);
    assert_eq!(store.piece_presence(id).unwrap(), [true, true, true]);
    store.set_file_priority(id, 0, High, 0..3).unwrap();
    assert_eq!(store.file_priorities(id, 1).unwrap(), [High]);
    assert_eq!(store.piece_presence(id).unwrap(), [false, false, false]);
}

#[test]
fn an_older_session_defaults_to_normal_and_persists_torrent_priority_separately() {
    use underpass_core::{FilePriority, TorrentPriority};

    let path = std::env::temp_dir().join(format!("underpass-torrent-priority-{}.db", std::process::id()));
    let torrent = parse_torrent(&sample_torrent(1, 16_384)).unwrap();
    let id = {
        let store = Store::open(&path).unwrap();
        let id = store.add_torrent(&torrent, "downloads").unwrap();
        store.set_file_priority(id, 0, FilePriority::High, 0..0).unwrap();
        store.connection().execute_batch(
            "ALTER TABLE torrent DROP COLUMN priority;
             PRAGMA user_version = 0;",
        ).unwrap();
        id
    };
    {
        let store = Store::open(&path).unwrap();
        assert_eq!(store.torrent(id).unwrap().priority, TorrentPriority::Normal);
        store.set_torrent_priority(id, TorrentPriority::High).unwrap();
    }
    {
        let store = Store::open(&path).unwrap();
        assert_eq!(store.list_torrents().unwrap()[0].priority, TorrentPriority::High);
        assert_eq!(store.file_priorities(id, 1).unwrap(), [FilePriority::High]);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn an_older_sessions_magnets_keep_the_folder_they_were_saved_with() {
    let path = std::env::temp_dir().join(format!("underpass-magnet-auto-dir-{}.db", std::process::id()));
    {
        let store = Store::open(&path).unwrap();
        // Recreate the magnet table from before a folder could be automatic.
        store.connection().execute_batch(
            "ALTER TABLE magnet DROP COLUMN auto_dir;
             INSERT INTO magnet (uri, download_dir, added_at) VALUES ('magnet:?xt=urn:btih:aa', 'D:/dl', 0);
             PRAGMA user_version = 1;",
        ).unwrap();
    }
    {
        let store = Store::open(&path).unwrap();
        let listed = store.list_magnets().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].2.as_str(), listed[0].3), ("D:/dl", false));
        store.add_magnet("magnet:?xt=urn:btih:bb", "E:/dl", true).unwrap();
        assert!(store.list_magnets().unwrap()[1].3);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn widening_both_priority_constraints_preserves_old_values_and_saves_low() {
    use underpass_core::{FilePriority, TorrentPriority};

    let path = std::env::temp_dir().join(format!("underpass-low-priority-{}.db", std::process::id()));
    let torrent = parse_torrent(&sample_torrent(1, 16_384)).unwrap();
    let id = {
        let store = Store::open(&path).unwrap();
        // Recreate the constraints used before Low was supported.
        store.connection().execute_batch(
            "ALTER TABLE torrent DROP COLUMN priority;
             ALTER TABLE torrent ADD COLUMN priority INTEGER NOT NULL DEFAULT 0 CHECK (priority IN (0, 1));
             ALTER TABLE file_priority DROP COLUMN priority;
             ALTER TABLE file_priority ADD COLUMN priority INTEGER NOT NULL DEFAULT 0 CHECK (priority BETWEEN 0 AND 2);
             PRAGMA user_version = 0;",
        ).unwrap();
        store
            .add_torrent_with_priorities(
                &torrent,
                "downloads",
                &[FilePriority::DoNotDownload],
                TorrentState::Paused,
                TorrentPriority::High,
            )
            .unwrap()
    };
    {
        let store = Store::open(&path).unwrap();
        assert_eq!(store.torrent(id).unwrap().priority, TorrentPriority::High);
        assert_eq!(store.file_priorities(id, 1).unwrap(), [FilePriority::DoNotDownload]);
        store.set_torrent_priority(id, TorrentPriority::Low).unwrap();
        store.set_file_priority(id, 0, FilePriority::Low, 0..1).unwrap();
    }
    {
        let store = Store::open(&path).unwrap();
        assert_eq!(store.torrent(id).unwrap().priority, TorrentPriority::Low);
        assert_eq!(store.file_priorities(id, 1).unwrap(), [FilePriority::Low]);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn add_and_read_back_a_torrent() {
    let s = Store::open_in_memory().unwrap();
    let raw = sample_torrent(4, 16_384);
    let t = parse_torrent(&raw).unwrap();
    let id = s.add_torrent(&t, r"C:\Downloads").unwrap();

    let got = s.torrent(id).unwrap();
    assert_eq!(got.info_hash, t.info_hash);
    assert_eq!(got.name, "file1");
    assert_eq!(got.piece_count, 4);
    assert_eq!(got.piece_length, 16_384);
    assert_eq!(got.total_length, 4 * 16_384);
    assert_eq!(got.download_dir, r"C:\Downloads");
    assert_eq!(got.v1_piece_hashes, t.v1_piece_hashes, "hashes round-trip");
    assert!(got.metadata.is_some());

    // Re-parsing the restored metadata yields the same torrent (FR-31).
    let restored = got.to_torrent().unwrap();
    assert_eq!(restored.info_hash, t.info_hash);
    assert_eq!(restored.total_length, t.total_length);
    assert_eq!(restored.files.len(), t.files.len());
}

#[test]
fn a_hybrid_keeps_its_v1_hashes_and_v2_info_hash() {
    // A hybrid downloads through its v1 half; its v2 info hash is kept for
    // matching a magnet's btmh.
    let s = Store::open_in_memory().unwrap();
    let raw = sample_torrent(2, 16_384);
    let mut t = parse_torrent(&raw).unwrap();
    t.compat = underpass_core::Compat::Hybrid;
    t.info_hash_v2 = Some([9u8; 20]);

    let id = s.add_torrent(&t, r"D:\x").unwrap();
    let got = s.torrent(id).unwrap();
    assert_eq!(got.v1_piece_hashes.len(), 2, "v1 hashes stored at 20 bytes each");
    assert_eq!(got.compat, underpass_core::Compat::Hybrid);
    assert_eq!(got.info_hash_v2, Some([9u8; 20]));
}

#[test]
fn a_v2_only_torrent_is_restored_with_its_v2_hashes() {
    // Nothing v2-specific is stored: the saved .torrent holds the piece
    // layers, and the restore parses it again (PLAN-architecture.md A6a).
    // The published torrent it uses is not in the repository.
    let Ok(raw) = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/fixtures/bittorrent-v2-test.torrent"),
    ) else {
        eprintln!("skipped: bittorrent-v2-test.torrent is not in core/tests/fixtures");
        return;
    };
    let t = parse_torrent(&raw).unwrap();
    let s = Store::open_in_memory().unwrap();
    let id = s.add_torrent(&t, r"D:\v2").unwrap();
    let got = s.torrent(id).unwrap();
    assert_eq!(got.compat, underpass_core::Compat::V2);
    assert_eq!(got.info_hash, t.info_hash);
    assert!(got.v1_piece_hashes.is_empty());
    assert_eq!(s.find_by_info_hash(&t.info_hash).unwrap(), Some(id));
    let restored = got.to_torrent().unwrap();
    assert_eq!(restored.compat, underpass_core::Compat::V2);
    assert_eq!(restored.v2_piece_hashes, t.v2_piece_hashes);
    assert_eq!(restored.files, t.files);
}

#[test]
fn piece_rows_are_created_and_read_back() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(5, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();

    assert_eq!(s.piece_presence(id).unwrap(), vec![false; 5]);
    assert_eq!(s.completed_piece_count(id).unwrap(), 0);

    s.mark_piece_present(id, 2).unwrap();
    assert_eq!(s.completed_piece_count(id).unwrap(), 1);
    let presence = s.piece_presence(id).unwrap();
    assert!(presence[2]);
    assert!(!presence[0]);

    // Bulk replace, as after a re-verify (FR-7).
    s.set_piece_presence(id, &[true, true, false, true, true]).unwrap();
    assert_eq!(
        s.piece_presence(id).unwrap(),
        vec![true, true, false, true, true]
    );
    assert_eq!(s.completed_piece_count(id).unwrap(), 4);
}

#[test]
fn state_and_reason_round_trip() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(1, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();

    s.set_state(id, TorrentState::Downloading, Some("waiting for peers"))
        .unwrap();
    let got = s.torrent(id).unwrap();
    assert_eq!(got.state, TorrentState::Downloading);
    assert_eq!(got.reason.as_deref(), Some("waiting for peers"));

    s.set_state(id, TorrentState::Error, Some("disk error")).unwrap();
    let got = s.torrent(id).unwrap();
    assert_eq!(got.state, TorrentState::Error);
    assert_eq!(got.reason.as_deref(), Some("disk error"));

    s.set_state(id, TorrentState::Seeding, None).unwrap();
    assert_eq!(s.torrent(id).unwrap().reason, None);
}

#[test]
fn counters_and_completion() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(1, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();

    s.set_counters(id, 123_456, 65_536).unwrap();
    let got = s.torrent(id).unwrap();
    assert_eq!(got.downloaded, 123_456);
    assert_eq!(got.uploaded, 65_536);

    assert!(got.completed_at.is_none());
    s.mark_complete(id).unwrap();
    let got = s.torrent(id).unwrap();
    assert!(got.completed_at.is_some());
    assert_eq!(got.state, TorrentState::Seeding);
}

#[test]
fn an_older_session_gains_the_seeding_time_and_keeps_its_torrents() {
    let path = std::env::temp_dir().join(format!("underpass-seeded-secs-{}.db", std::process::id()));
    let id = {
        let store = Store::open(&path).unwrap();
        let id = store.add_torrent(&parse_torrent(&sample_torrent(1, 16_384)).unwrap(), "D").unwrap();
        store.set_limits(id, Some(2.5), None, Some(1_000), None).unwrap();
        store.connection().execute_batch(
            "ALTER TABLE torrent DROP COLUMN seeded_secs;
             PRAGMA user_version = 2;",
        ).unwrap();
        id
    };
    {
        let store = Store::open(&path).unwrap();
        let got = store.torrent(id).unwrap();
        assert_eq!((got.ratio_limit, got.dl_limit, got.seeded_secs), (Some(2.5), Some(1_000), 0));
        store.set_seeded_secs(id, 90).unwrap();
        assert_eq!(store.list_torrents().unwrap()[0].seeded_secs, 90);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn an_older_session_gains_editable_trackers_and_keeps_its_own() {
    let path = std::env::temp_dir().join(format!("underpass-trackers-{}.db", std::process::id()));
    let (id, magnet) = {
        let store = Store::open(&path).unwrap();
        let id = store.add_torrent(&parse_torrent(&sample_torrent(1, 16_384)).unwrap(), "D").unwrap();
        let magnet = store.add_magnet("magnet:?xt=urn:btih:aa", "D", false).unwrap();
        store.connection().execute_batch(
            "ALTER TABLE torrent DROP COLUMN trackers;
             ALTER TABLE magnet DROP COLUMN trackers;
             PRAGMA user_version = 3;",
        ).unwrap();
        (id, magnet)
    };
    {
        let store = Store::open(&path).unwrap();
        assert_eq!(store.torrent(id).unwrap().trackers, None);
        assert_eq!(store.magnet_trackers(magnet).unwrap(), None);
        store.set_trackers(id, "http://a/\n").unwrap();
        // An emptied list is not the same as one never edited.
        store.set_magnet_trackers(magnet, "").unwrap();
        assert_eq!(store.list_torrents().unwrap()[0].trackers.as_deref(), Some("http://a/\n"));
        assert_eq!(store.magnet_trackers(magnet).unwrap().as_deref(), Some(""));
        assert!(store.set_trackers(id + 1, "").is_err());
        assert!(store.set_magnet_trackers(magnet + 1, "").is_err());
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn limits_round_trip() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(1, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();

    s.set_limits(id, Some(2.5), Some(3600), Some(1_000_000), Some(250_000))
        .unwrap();
    let got = s.torrent(id).unwrap();
    assert_eq!(got.ratio_limit, Some(2.5));
    assert_eq!(got.seeding_time_limit, Some(3600));
    assert_eq!(got.dl_limit, Some(1_000_000));
    assert_eq!(got.ul_limit, Some(250_000));

    // "No limit" clears the values.
    s.set_limits(id, None, None, None, None).unwrap();
    let got = s.torrent(id).unwrap();
    assert_eq!(got.ratio_limit, None);
    assert_eq!(got.dl_limit, None);
}

#[test]
fn duplicate_detection_by_info_hash() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(1, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();

    assert_eq!(s.find_by_info_hash(&t.info_hash).unwrap(), Some(id));
    assert_eq!(s.find_by_info_hash(&[0u8; 20]).unwrap(), None);
}

#[test]
fn list_is_newest_first() {
    let s = Store::open_in_memory().unwrap();
    let a = s.add_torrent(&parse_torrent(&sample_torrent(1, 16_384)).unwrap(), "D").unwrap();
    let b = s.add_torrent(&parse_torrent(&sample_torrent(2, 16_384)).unwrap(), "D").unwrap();
    let list = s.list_torrents().unwrap();
    assert_eq!(list.len(), 2);
    // added_at may tie within the same second, so the id breaks the tie.
    assert_eq!(list[0].id, b);
    assert_eq!(list[1].id, a);
}

#[test]
fn remove_cascades_to_children() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(3, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();
    let addr = PeerAddr::new(Ipv4Addr::new(10, 0, 0, 1), 6881);
    s.upsert_peer(PeerSource::Tracker, Some(id), addr, None).unwrap();

    s.remove_torrent(id).unwrap();
    assert!(s.torrent(id).is_err(), "torrent row is gone");
    assert!(s.piece_presence(id).unwrap().is_empty(), "piece rows cascaded");
    assert!(s.peers_for(id).unwrap().is_empty(), "peer rows cascaded");
}

#[test]
fn peer_upsert_is_idempotent_per_address() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(1, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();
    let addr = PeerAddr::new(Ipv4Addr::new(1, 2, 3, 4), 51413);

    s.upsert_peer(PeerSource::Tracker, Some(id), addr, None).unwrap();
    s.upsert_peer(PeerSource::Tracker, Some(id), addr, None).unwrap();
    assert_eq!(s.peers_for(id).unwrap().len(), 1, "repeat sighting updates in place");

    // A different source is a different row.
    s.upsert_peer(PeerSource::Dht, Some(id), addr, None).unwrap();
    assert_eq!(s.peers_for(id).unwrap().len(), 2);
}

#[test]
fn peer_id_is_stored_and_preserved_on_update() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(1, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();
    let addr = PeerAddr::new(Ipv4Addr::new(5, 6, 7, 8), 1234);
    let pid = [0xAB; 20];

    s.upsert_peer(PeerSource::Pex, Some(id), addr, Some(&pid)).unwrap();
    let peers = s.peers_for(id).unwrap();
    assert_eq!(peers[0].peer_id, Some(pid));

    // A later sighting without an id must not erase the known one.
    s.upsert_peer(PeerSource::Pex, Some(id), addr, None).unwrap();
    assert_eq!(s.peers_for(id).unwrap()[0].peer_id, Some(pid));
}

#[test]
fn settings_round_trip() {
    let s = Store::open_in_memory().unwrap();
    assert_eq!(s.setting("missing").unwrap(), None);

    s.set_setting_str("download_dir", r"C:\Torrents").unwrap();
    assert_eq!(
        s.setting_str("download_dir").unwrap().as_deref(),
        Some(r"C:\Torrents")
    );

    s.set_setting_u64("listen_port", 6881).unwrap();
    assert_eq!(s.setting_u64("listen_port").unwrap(), Some(6881));

    s.set_setting("raw", b"\x00\x01\x02").unwrap();
    assert_eq!(s.setting("raw").unwrap(), Some(vec![0, 1, 2]));

    // Overwriting replaces the value.
    s.set_setting_str("download_dir", "D:\\Other").unwrap();
    assert_eq!(s.setting_str("download_dir").unwrap().as_deref(), Some("D:\\Other"));
}

#[test]
fn clean_shutdown_flag_defaults_to_true_and_can_be_cleared() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(1, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();
    assert!(s.torrent(id).unwrap().clean_shutdown, "clean by default");

    // Simulate a crash: the flag is cleared on the next start.
    s.set_clean_shutdown(false).unwrap();
    assert!(!s.torrent(id).unwrap().clean_shutdown, "unclean shutdown is recorded");
}

#[test]
fn checkpoint_succeeds() {
    let s = Store::open_in_memory().unwrap();
    s.checkpoint().unwrap();
}

#[test]
fn persisted_database_reopens_with_its_contents() {
    // FR-31 / AC-24: a restart must restore the session.
    let dir = std::env::temp_dir().join(format!("underpass-store-test-{}", std::process::id()));
    let path = dir.join("session.db");
    let _ = std::fs::remove_file(&path);

    let id;
    let info_hash;
    {
        let s = Store::open(&path).unwrap();
        let t = parse_torrent(&sample_torrent(3, 16_384)).unwrap();
        info_hash = t.info_hash;
        id = s.add_torrent(&t, r"C:\Data").unwrap();
        s.mark_piece_present(id, 0).unwrap();
        s.set_state(id, TorrentState::Seeding, None).unwrap();
        s.set_setting_str("client_id", "-UP0100-abcdefghijkl").unwrap();
        s.checkpoint().unwrap();
    }

    {
        let s = Store::open(&path).unwrap();
        let got = s.torrent(id).unwrap();
        assert_eq!(got.info_hash, info_hash);
        assert_eq!(got.state, TorrentState::Seeding);
        assert!(s.piece_presence(id).unwrap()[0]);
        assert_eq!(
            s.setting_str("client_id").unwrap().as_deref(),
            Some("-UP0100-abcdefghijkl")
        );
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn peer_pruning_removes_stale_rows() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(1, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();
    let addr = PeerAddr::new(Ipv4Addr::new(1, 1, 1, 1), 1);
    s.upsert_peer(PeerSource::Tracker, Some(id), addr, None).unwrap();

    // A zero max-age means everything older than "now" goes; the row was
    // written at now, so it survives a strict comparison at the same second.
    let removed = s.prune_peers(-10).unwrap();
    assert_eq!(removed, 1, "a negative age removes the row");
    assert!(s.peers_for(id).unwrap().is_empty());
}


#[test]
fn a_pending_magnet_survives_and_can_be_forgotten() {
    // A magnet has no metadata yet, but the user added it, so it must come
    // back after a restart (FR-2, FR-28).
    let s = Store::open_in_memory().unwrap();
    let a = s.add_magnet("magnet:?xt=urn:btih:aa", "D:/dl", false).unwrap();
    let b = s.add_magnet("magnet:?xt=urn:btih:bb", "E:/dl", true).unwrap();
    let listed = s.list_magnets().unwrap();
    assert_eq!(
        listed,
        vec![
            (a, "magnet:?xt=urn:btih:aa".to_string(), "D:/dl".to_string(), false),
            (b, "magnet:?xt=urn:btih:bb".to_string(), "E:/dl".to_string(), true),
        ]
    );
    // Choosing a folder for it makes that folder final.
    s.set_magnet_dir(b, "F:/dl").unwrap();
    assert_eq!(s.list_magnets().unwrap()[1].2, "F:/dl");
    assert!(!s.list_magnets().unwrap()[1].3);
    s.remove_magnet(a).unwrap();
    assert_eq!(s.list_magnets().unwrap().len(), 1);
}

#[test]
fn a_single_piece_is_recorded_as_present() {
    // Pieces are recorded as they complete, so a crash loses at most the one
    // in flight (FR-31, NFR-21).
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(4, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();
    s.mark_piece_present(id, 2).unwrap();
    assert_eq!(s.piece_presence(id).unwrap(), vec![false, false, true, false]);
}

#[test]
fn several_pieces_are_marked_in_one_call() {
    let s = Store::open_in_memory().unwrap();
    let t = parse_torrent(&sample_torrent(6, 16_384)).unwrap();
    let id = s.add_torrent(&t, "D").unwrap();
    s.mark_pieces_present(id, &[]).unwrap();
    s.mark_pieces_present(id, &[0, 3, 5]).unwrap();
    assert_eq!(
        s.piece_presence(id).unwrap(),
        vec![true, false, false, true, false, true]
    );
}

#[test]
fn a_database_from_a_newer_build_is_refused() {
    let dir = std::env::temp_dir().join(format!("underpass-store-newer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("session.db");
    drop(Store::open(&path).unwrap());
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", underpass_store::SCHEMA_VERSION + 1)
            .unwrap();
    }
    match Store::open(&path) {
        Err(underpass_store::StoreError::TooNew { found, supported }) => {
            assert_eq!(found, underpass_store::SCHEMA_VERSION + 1);
            assert_eq!(supported, underpass_store::SCHEMA_VERSION);
        }
        Err(e) => panic!("wrong error: {e}"),
        Ok(_) => panic!("a newer database was opened"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}
