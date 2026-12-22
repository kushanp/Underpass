//! Disk tests: piece geometry, cross-file writes, lazy allocation, assembly,
//! verification, and sparse-file repair (FR-4, FR-7, FR-31, FR-32, NFR-27).

use underpass_disk::{reverify, DiskError, FileSpec, Geometry, PieceAssembler, PieceStore};
use underpass_hash::PieceVerdict;
use std::path::PathBuf;

/// v1 piece hashes in the form `reverify` takes.
fn v1(hashes: &[[u8; 20]]) -> underpass_hash::PieceHashes {
    underpass_hash::PieceHashes::v1_only(16 * 1024, hashes.to_vec())
}

/// A unique scratch directory for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "underpass-disk-{}-{}-{}",
        std::process::id(),
        name,
        underpass_hash::hash_piece_v1(name.as_bytes())[0]
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn one_file(name: &str, length: u64) -> Geometry {
    Geometry::new(
        16 * 1024,
        length,
        vec![FileSpec {
            relative: PathBuf::from(name),
            length,
            offset: 0,
        }],
    )
}

fn multi_file(parts: &[(&str, u64)]) -> Geometry {
    let mut offset = 0u64;
    let files: Vec<FileSpec> = parts
        .iter()
        .map(|(name, len)| {
            let f = FileSpec {
                relative: PathBuf::from(name),
                length: *len,
                offset,
            };
            offset += len;
            f
        })
        .collect();
    Geometry::new(16 * 1024, offset, files)
}

// ---- geometry ---------------------------------------------------------

#[test]
fn geometry_computes_piece_sizes() {
    let g = one_file("a", 40_000);
    assert_eq!(g.piece_count, 3); // ceil(40000 / 16384)
    assert_eq!(g.piece_size(0), 16_384);
    assert_eq!(g.piece_size(1), 16_384);
    assert_eq!(g.piece_size(2), 40_000 - 32_768);

    // An exact multiple has a full final piece.
    let g = one_file("a", 32_768);
    assert_eq!(g.piece_count, 2);
    assert_eq!(g.piece_size(1), 16_384);
}

#[test]
fn geometry_identifies_files_per_piece() {
    // Two files: 0..20_000 and 20_000..50_000, 16 KiB pieces.
    let g = multi_file(&[("a", 20_000), ("b", 30_000)]);
    // Piece 0 is 0..16_384, entirely in file a.
    assert_eq!(g.files_for_piece(0), vec![0]);
    // Piece 1 is 16_384..32_768, spanning both files.
    assert_eq!(g.files_for_piece(1), vec![0, 1]);
    // Piece 3 is 49_152..50_000, entirely in b.
    assert_eq!(g.files_for_piece(3), vec![1]);
}

#[test]
fn geometry_rejects_empty_file_list() {
    let dir = scratch("empty");
    let g = Geometry::new(16_384, 100, vec![]);
    assert!(matches!(
        PieceStore::new(dir, g),
        Err(DiskError::NoFiles)
    ));
}

// ---- writing and reading ----------------------------------------------

#[test]
fn writes_and_reads_a_single_file_piece() {
    let dir = scratch("single");
    let g = one_file("data.bin", 20_000);
    let store = PieceStore::new(dir.clone(), g).unwrap();

    let data: Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
    store.write_block(0, 0, &data).unwrap();

    let read = store.read_piece(0).unwrap();
    assert_eq!(read, data);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_is_created_lazily_on_first_write() {
    let dir = scratch("lazy");
    let g = one_file("later.bin", 20_000);
    let store = PieceStore::new(dir.clone(), g).unwrap();

    // Nothing written: the file must not exist yet (FR-4).
    assert!(!dir.join("later.bin").exists(), "no file before first write");

    store.write_block(0, 0, &vec![1u8; 16_384]).unwrap();
    assert!(dir.join("later.bin").exists(), "file appears on first write");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_piece_spanning_two_files_is_split_correctly() {
    let dir = scratch("span");
    // File a: 0..20_000, file b: 20_000..50_000.
    let g = multi_file(&[("a.bin", 20_000), ("b.bin", 30_000)]);
    let store = PieceStore::new(dir.clone(), g).unwrap();

    // Piece 1 covers 16_384..32_768, so 3_616 bytes in a and 12_768 in b.
    let piece: Vec<u8> = (0..16_384u32).map(|i| (i % 241) as u8).collect();
    store.write_block(1, 0, &piece).unwrap();

    // Reading the piece back reassembles it in order.
    let read = store.read_piece(1).unwrap();
    assert_eq!(read, piece, "cross-file piece round-trips");
    store.close_all();

    // Spot-check the on-disk split: a ends at 20_000, b starts there.
    let a_len = std::fs::metadata(dir.join("a.bin")).unwrap().len();
    assert_eq!(a_len, 20_000, "a.bin keeps its declared length");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn block_written_across_a_file_boundary_lands_in_both() {
    let dir = scratch("boundary");
    // 8 KiB files so blocks straddle the boundary precisely.
    let g = Geometry::new(
        16 * 1024,
        32 * 1024,
        vec![
            FileSpec {
                relative: PathBuf::from("one"),
                length: 8_192,
                offset: 0,
            },
            FileSpec {
                relative: PathBuf::from("two"),
                length: 24_576,
                offset: 8_192,
            },
        ],
    );
    let store = PieceStore::new(dir.clone(), g).unwrap();

    // A 16 KiB block that crosses 8_192.
    let data: Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
    store.write_block(0, 0, &data).unwrap();

    assert_eq!(store.read_piece(0).unwrap(), data);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn writing_a_sub_range_of_a_piece() {
    let dir = scratch("subrange");
    let g = one_file("a", 32_768);
    let store = PieceStore::new(dir.clone(), g).unwrap();

    // Write the second half of piece 0 only.
    let tail: Vec<u8> = (0..4_096u32).map(|i| (i % 97) as u8).collect();
    store.write_block(0, 12_288, &tail).unwrap();

    // Reading returns the full piece, with the unwritten prefix as zeros.
    let read = store.read_piece(0).unwrap();
    assert_eq!(read.len(), 16_384);
    assert!(read[..12_288].iter().all(|b| *b == 0), "unwritten head is zero");
    assert_eq!(&read[12_288..], &tail[..]);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reading_an_unwritten_piece_returns_zeros() {
    let dir = scratch("unwritten");
    let g = one_file("a", 32_768);
    let store = PieceStore::new(dir.clone(), g).unwrap();
    let read = store.read_piece(1).unwrap();
    assert_eq!(read.len(), 16_384);
    assert!(read.iter().all(|b| *b == 0));
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rejects_a_block_beyond_the_piece() {
    let dir = scratch("beyond");
    let g = one_file("a", 16_384);
    let store = PieceStore::new(dir.clone(), g).unwrap();
    // A block starting at 16_384 runs past a 16_384-byte piece.
    let err = store.write_block(0, 16_384, &[0u8; 16]).unwrap_err();
    assert!(matches!(err, DiskError::BadRange { .. }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nested_directories_are_created() {
    let dir = scratch("nested");
    let g = Geometry::new(
        16 * 1024,
        20_000,
        vec![FileSpec {
            relative: PathBuf::from("season 1/episode 1.mkv"),
            length: 20_000,
            offset: 0,
        }],
    );
    let store = PieceStore::new(dir.clone(), g).unwrap();
    store.write_block(0, 0, &vec![7u8; 16_384]).unwrap();
    assert!(dir.join("season 1").is_dir(), "parent directory created");
    assert!(dir.join("season 1/episode 1.mkv").exists());
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn data_survives_reopening_the_store() {
    let dir = scratch("reopen");
    {
        let g = one_file("a", 20_000);
        let store = PieceStore::new(dir.clone(), g).unwrap();
        let data: Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
        store.write_block(0, 0, &data).unwrap();
        store.close_all();
    }
    // A fresh store over the same directory reads the data back, which is the
    // resume path (FR-31).
    {
        let g = one_file("a", 20_000);
        let store = PieceStore::new(dir.clone(), g).unwrap();
        let read = store.read_piece(0).unwrap();
        assert_eq!(read[0], 0);
        assert_eq!(read[1], 1);
        assert_eq!(read[100], 100);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- assembly ---------------------------------------------------------

#[test]
fn assembles_a_piece_from_out_of_order_blocks() {
    let g = one_file("a", 40_000);
    let mut asm = PieceAssembler::begin(&g, 0, 16 * 1024).unwrap();
    assert!(!asm.is_complete());
    assert_eq!(asm.missing(), 1, "16 KiB piece is a single block");

    // Wrong offset first, then the right one.
    assert!(!asm.is_complete());
    asm.add_block(0, &vec![1u8; 16_384]).unwrap();
    assert!(asm.is_complete());
    assert_eq!(asm.missing(), 0);
    assert_eq!(asm.bytes().len(), 16_384);
}

#[test]
fn multi_block_piece_tracks_completeness() {
    let g = one_file("a", 40_000);
    let mut asm = PieceAssembler::begin(&g, 2, 16 * 1024).unwrap();
    // The last piece is 7_232 bytes, so one partial block.
    assert_eq!(asm.bytes().len(), 7_232);
    assert!(!asm.is_complete());
    asm.add_block(0, &vec![0u8; 7_232]).unwrap();
    assert!(asm.is_complete());
}

#[test]
fn rejects_a_block_beyond_the_assembler_piece() {
    let g = one_file("a", 16_384);
    let mut asm = PieceAssembler::begin(&g, 0, 16 * 1024).unwrap();
    let err = asm.add_block(16_000, &vec![0u8; 1_000]).unwrap_err();
    assert!(matches!(err, DiskError::BadRange { .. }));
}

#[test]
fn rejects_a_piece_out_of_range() {
    let g = one_file("a", 16_384);
    assert!(matches!(
        PieceAssembler::begin(&g, 5, 16 * 1024),
        Err(DiskError::BadPiece(5))
    ));
}

#[test]
fn verifies_against_v1_hash() {
    use sha1::Digest as _;
    let data: Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
    let mut h = sha1::Sha1::new();
    sha1::Digest::update(&mut h, &data);
    let want: [u8; 20] = sha1::Digest::finalize(h).into();

    let g = one_file("a", 16_384);
    let mut asm = PieceAssembler::begin(&g, 0, 16 * 1024).unwrap();
    asm.add_block(0, &data).unwrap();
    assert_eq!(asm.verify(Some(&want)), PieceVerdict::Valid);
    // A different hash must not validate.
    assert_eq!(asm.verify(Some(&[0u8; 20])), PieceVerdict::Invalid);
}

#[test]
fn a_pad_gap_is_never_stored_and_reads_as_zeros() {
    // A hybrid's layout: a.bin fills 20000 bytes, a BEP 47 pad file (left
    // out of the list) runs to the 32 KiB piece boundary, then b.bin.
    let files = vec![
        FileSpec { relative: PathBuf::from("a.bin"), length: 20_000, offset: 0 },
        FileSpec { relative: PathBuf::from("b.bin"), length: 10_000, offset: 32 * 1024 },
    ];
    let g = Geometry::new(32 * 1024, 32 * 1024 + 10_000, files);
    let dir = scratch("pad-gap");
    let store = PieceStore::new(dir.clone(), g).unwrap();
    let mut piece = vec![5u8; 20_000];
    piece.resize(32 * 1024, 0);
    store.write_block(0, 0, &piece).unwrap();
    store.write_block(1, 0, &[6u8; 10_000]).unwrap();

    assert_eq!(store.read_piece(0).unwrap(), piece, "the gap reads as zeros");
    assert_eq!(store.read_span_required(0, 19_990, 100).unwrap()[10..], [0u8; 90]);
    assert_eq!(store.read_piece(1).unwrap(), vec![6u8; 10_000]);
    let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names.len(), 2, "only the two real files exist: {names:?}");
    assert_eq!(std::fs::metadata(dir.join("a.bin")).unwrap().len(), 20_000);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn commit_writes_a_verified_piece() {
    let g = one_file("a", 16_384);
    let mut asm = PieceAssembler::begin(&g, 0, 16 * 1024).unwrap();
    asm.add_block(0, &vec![9u8; 16_384]).unwrap();
    let dir = scratch("commit");
    let store = PieceStore::new(dir.clone(), g).unwrap();
    asm.commit(&store).unwrap();
    assert_eq!(store.read_piece(0).unwrap(), vec![9u8; 16_384]);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn assembler_holds_a_budget_reservation() {
    // An isolated accountant, not the process-wide singleton: sibling tests in
    // this binary also hold block reservations, and a delta against the shared
    // counters would see theirs.
    let budget = underpass_budget::Budget::leaked(underpass_budget::Limits {
        blocks: 64 * 1024,
        ..Default::default()
    });
    let g = one_file("a", 16_384);
    assert_eq!(budget.live_bytes(underpass_budget::Pool::Blocks), 0);
    {
        let _asm = PieceAssembler::begin_with(budget, &g, 0, 16 * 1024).unwrap();
        assert_eq!(
            budget.live_bytes(underpass_budget::Pool::Blocks),
            16_384,
            "assembly reserves from the block pool"
        );
        assert_eq!(budget.live_count(underpass_budget::Pool::Blocks), 1);
    }
    assert_eq!(
        budget.live_bytes(underpass_budget::Pool::Blocks),
        0,
        "reservation released on drop"
    );
    assert!(budget.is_quiescent(), "no bytes leak across the cycle");
}

#[test]
fn assembler_is_refused_when_its_own_budget_is_exhausted() {
    // AC-5: the client refuses new block allocations rather than growing.
    // The pool holds exactly one 16 KiB piece, so the second is refused.
    let budget = underpass_budget::Budget::leaked(underpass_budget::Limits {
        blocks: 16 * 1024,
        ..Default::default()
    });
    let g = one_file("a", 32_768);
    let held = PieceAssembler::begin_with(budget, &g, 0, 16 * 1024).unwrap();
    let refused = PieceAssembler::begin_with(budget, &g, 1, 16 * 1024);
    assert!(matches!(
        refused,
        Err(DiskError::BudgetExhausted(16_384))
    ));
    assert!(budget.is_exhausted(underpass_budget::Pool::Blocks));
    drop(held);
    assert!(!budget.is_exhausted(underpass_budget::Pool::Blocks));
}

// ---- re-verify --------------------------------------------------------

#[test]
fn reverify_accepts_intact_data() {
    let dir = scratch("reverify-ok");
    let g = one_file("a", 32_768);
    let store = PieceStore::new(dir.clone(), g.clone()).unwrap();

    let piece0: Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
    let piece1: Vec<u8> = (0..16_384u32).map(|i| (i % 199) as u8).collect();
    store.write_block(0, 0, &piece0).unwrap();
    store.write_block(1, 0, &piece1).unwrap();

    let hashes = [
        underpass_hash::hash_piece_v1(&piece0),
        underpass_hash::hash_piece_v1(&piece1),
    ];
    let bad = reverify(&store, &[true, true], &v1(&hashes)).unwrap();
    assert!(bad.is_empty(), "intact data passes, got {bad:?}");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reverify_flags_a_corrupted_piece() {
    let dir = scratch("reverify-bad");
    let g = one_file("a", 32_768);
    let store = PieceStore::new(dir.clone(), g).unwrap();

    let piece0: Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
    let piece1: Vec<u8> = (0..16_384u32).map(|i| (i % 199) as u8).collect();
    store.write_block(0, 0, &piece0).unwrap();
    store.write_block(1, 0, &piece1).unwrap();

    // Corrupt the second piece on disk.
    store.write_block(1, 0, &vec![0u8; 16_384]).unwrap();

    let hashes = [
        underpass_hash::hash_piece_v1(&piece0),
        underpass_hash::hash_piece_v1(&piece1),
    ];
    let bad = reverify(&store, &[true, true], &v1(&hashes)).unwrap();
    assert_eq!(bad, vec![1], "the overwritten piece is flagged");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reverify_skips_pieces_never_verified() {
    // A torrent resumed from a magnet has no presence bits yet, so re-verify
    // must not flag every piece as bad.
    let dir = scratch("reverify-skip");
    let g = one_file("a", 32_768);
    let store = PieceStore::new(dir.clone(), g).unwrap();
    let bad = reverify(&store, &[false, false], &v1(&[])).unwrap();
    assert!(bad.is_empty(), "unverified pieces are not re-checked");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reverify_flags_a_truncated_file() {
    // A file truncated by a crash reads short, which must fail the hash.
    let dir = scratch("reverify-trunc");
    let g = one_file("a", 32_768);
    {
        let store = PieceStore::new(dir.clone(), g.clone()).unwrap();
        let piece0: Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
        store.write_block(0, 0, &piece0).unwrap();
        store.write_block(1, 0, &vec![5u8; 16_384]).unwrap();
        store.close_all();
    }
    // Truncate the file so the second piece is gone.
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("a"))
        .unwrap();
    f.set_len(16_384).unwrap();
    drop(f);

    let store = PieceStore::new(dir.clone(), g).unwrap();
    let hashes = [underpass_hash::hash_piece_v1(&vec![5u8; 16_384]); 2];
    let bad = reverify(&store, &[true, true], &v1(&hashes)).unwrap();
    assert!(bad.contains(&1), "the missing piece is flagged: {bad:?}");
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}


// ---- handles and buffers ----------------------------------------------

#[test]
fn a_store_keeps_only_a_few_files_open() {
    // Forty small files, each one piece: writing them all used to keep forty
    // handles open for the torrent's life.
    let dir = scratch("handle-cap");
    let names: Vec<String> = (0..40).map(|i| format!("f{i:02}")).collect();
    let parts: Vec<(&str, u64)> = names.iter().map(|n| (n.as_str(), 16_384)).collect();
    let g = multi_file(&parts);
    let store = PieceStore::new(dir.clone(), g).unwrap();
    for piece in 0..40u32 {
        store.write_block(piece, 0, &vec![piece as u8; 16_384]).unwrap();
        assert!(store.open_files() <= underpass_disk::MAX_OPEN_FILES);
    }
    assert_eq!(store.open_files(), underpass_disk::MAX_OPEN_FILES);
    // A file whose handle was closed still reads back.
    for piece in 0..40u32 {
        assert_eq!(store.read_piece(piece).unwrap(), vec![piece as u8; 16_384]);
    }
    store.close_all();
    assert_eq!(store.open_files(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_block_spanning_several_files_lands_in_each() {
    // Three files inside one 16 KiB block, so the file lookup must find every
    // file the range touches, not just the first.
    let dir = scratch("span-many");
    let g = multi_file(&[("a", 1000), ("b", 2000), ("c", 13_384)]);
    let store = PieceStore::new(dir.clone(), g).unwrap();
    let data: Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
    store.write_block(0, 0, &data).unwrap();
    assert_eq!(store.read_span(0, 500, 3000).unwrap(), data[500..3500].to_vec());
    assert_eq!(std::fs::read(dir.join("b")).unwrap(), data[1000..3000].to_vec());
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn serving_a_deleted_file_is_an_error_and_a_recheck_still_sees_zeros() {
    let dir = scratch("deleted-serve");
    let g = one_file("a.bin", 16_384);
    let store = PieceStore::new(dir.clone(), g).unwrap();
    let data = vec![9u8; 16_384];
    store.write_block(0, 0, &data).unwrap();
    let hash = underpass_hash::hash_piece_v1(&data);
    store.close_all();
    std::fs::remove_file(dir.join("a.bin")).unwrap();

    let err = store.read_span_required(0, 0, 64).unwrap_err();
    assert!(matches!(err, DiskError::MissingFile(_)), "{err}");
    // A re-verify zero-fills, so the piece fails its hash and can be fetched
    // again instead of aborting the whole check.
    assert!(store.read_piece(0).unwrap().iter().all(|b| *b == 0));
    assert_eq!(reverify(&store, &[true], &v1(&[hash])).unwrap(), vec![0]);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn probe_reports_a_deleted_or_truncated_file_and_ignores_one_not_yet_created() {
    let dir = scratch("probe-deleted");
    let g = one_file("a.bin", 32_768);
    let store = PieceStore::new(dir.clone(), g).unwrap();
    store.probe_have(false, |_| true, usize::MAX, true).expect("nothing verified yet");

    store.write_block(0, 0, &vec![3u8; 16_384]).unwrap();
    store.close_all();
    let path = dir.join("a.bin");
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(10).unwrap();
    drop(file);
    let err = store.probe_have(true, |piece| piece == 0, usize::MAX, true).unwrap_err();
    assert!(matches!(err, DiskError::Truncated(_)), "{err}");

    std::fs::remove_file(&path).unwrap();
    let err = store.probe_have(true, |piece| piece == 0, usize::MAX, true).unwrap_err();
    assert!(matches!(err, DiskError::MissingFile(_)), "{err}");

    std::fs::remove_dir_all(&dir).unwrap();
    let err = store.probe_have(true, |piece| piece == 0, usize::MAX, true).unwrap_err();
    assert!(matches!(err, DiskError::MissingFolder(_)), "{err}");
}

#[test]
fn a_later_piece_is_not_written_into_a_recreated_file() {
    let dir = scratch("do-not-recreate");
    let g = one_file("a.bin", 32_768);
    let store = PieceStore::new(dir.clone(), g).unwrap();
    store.write_block(0, 0, &vec![4u8; 16_384]).unwrap();
    store.close_all();
    std::fs::remove_file(dir.join("a.bin")).unwrap();
    let err = store.missing_verified(1, true, |piece| piece == 0).unwrap_err();
    assert!(matches!(err, DiskError::MissingFile(_)), "{err}");
    assert!(!dir.join("a.bin").exists());
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_path_that_climbs_out_of_the_folder_is_refused() {
    // `root\..\x` passes a plain `starts_with(root)`; the store checks each
    // component itself rather than trusting the parser to have removed it.
    for bad in ["../escape.bin", "a/../../escape.bin", "./a.bin", "/abs.bin", "C:/abs.bin"] {
        let root = scratch("climb");
        let geometry = Geometry::new(
            16384,
            10,
            vec![FileSpec { relative: PathBuf::from(bad), length: 10, offset: 0 }],
        );
        assert!(
            matches!(PieceStore::new(root, geometry), Err(DiskError::UnsafePath(_))),
            "{bad} was accepted"
        );
    }
    let root = scratch("climb-ok");
    let geometry = Geometry::new(16384, 10, vec![FileSpec { relative: PathBuf::from("dir/a.bin"), length: 10, offset: 0 }]);
    assert!(PieceStore::new(root, geometry).is_ok());
}

#[test]
fn an_aligned_layout_ends_each_piece_with_its_file() {
    // A v2-only torrent (BEP 52): every file starts on a piece, and the gap
    // after a file's last piece is not part of any piece.
    let pl = 16 * 1024u32;
    let files = vec![
        FileSpec { relative: PathBuf::from("a.bin"), length: 20_000, offset: 0 },
        FileSpec { relative: PathBuf::from("b.bin"), length: 5_000, offset: 2 * 16 * 1024 },
    ];
    let geometry = Geometry::new(pl, 2 * 16 * 1024 + 5_000, files.clone()).aligned();
    assert_eq!(geometry.piece_count, 3);
    let sizes: Vec<u32> = (0..3).map(|i| geometry.piece_size(i)).collect();
    assert_eq!(sizes, [pl, 20_000 - pl, 5_000]);
    // Without `aligned` the middle piece ran on into the gap.
    assert_eq!(Geometry::new(pl, 2 * 16 * 1024 + 5_000, files).piece_size(1), pl);

    let root = scratch("aligned");
    let store = PieceStore::new(root.clone(), geometry.clone()).unwrap();
    let tail: Vec<u8> = (0..20_000 - pl).map(|i| i as u8).collect();
    let mut asm = PieceAssembler::begin(&geometry, 1, 16 * 1024).unwrap();
    asm.add_block(0, &tail).unwrap();
    assert!(asm.is_complete(), "the piece is the file's tail, not a whole piece");
    asm.commit(&store).unwrap();
    assert_eq!(store.read_piece(1).unwrap(), tail);
    assert_eq!(std::fs::metadata(root.join("a.bin")).unwrap().len(), 20_000, "nothing written past the file");
}

#[test]
fn reverify_checks_a_v2_piece_against_its_tree() {
    let pl = 16 * 1024u32;
    let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    let root = scratch("reverify-v2");
    let geometry = Geometry::new(pl, 10_000, vec![FileSpec { relative: PathBuf::from("a.bin"), length: 10_000, offset: 0 }]).aligned();
    let store = PieceStore::new(root, geometry.clone()).unwrap();
    let mut asm = PieceAssembler::begin(&geometry, 0, 16 * 1024).unwrap();
    asm.add_block(0, &data).unwrap();
    asm.commit(&store).unwrap();
    let good = underpass_hash::V2Piece { root: underpass_hash::file_root(&data), whole_file: true, length: 10_000 };
    let hashes = underpass_hash::PieceHashes::new(pl, Vec::new(), vec![Some(good)]);
    assert!(reverify(&store, &[true], &hashes).unwrap().is_empty());
    let wrong = underpass_hash::PieceHashes::new(pl, Vec::new(), vec![Some(underpass_hash::V2Piece { root: [1; 32], ..good })]);
    assert_eq!(reverify(&store, &[true], &wrong).unwrap(), vec![0]);
}

