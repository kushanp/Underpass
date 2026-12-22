//! Sparse files, durable writes and "disk full" (FR-63, NFR-21;
//! PLAN-architecture.md A1).

use std::path::PathBuf;
use std::time::{Duration, Instant};
use underpass_disk::{DiskError, FileSpec, Geometry, PieceStore};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("underpass-sparse-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// FILE_ATTRIBUTE_SPARSE_FILE.
const SPARSE: u32 = 0x200;

#[test]
fn a_first_write_at_the_end_of_a_50_gib_file_is_quick() {
    use std::os::windows::fs::MetadataExt;
    const GIB: u64 = 1024 * 1024 * 1024;
    let total = 50 * GIB;
    let piece_len = 4 * 1024 * 1024u32;
    let geometry = Geometry::new(
        piece_len,
        total,
        vec![FileSpec { relative: "big.bin".into(), length: total, offset: 0 }],
    );
    let dir = scratch("big");
    let store = PieceStore::new(dir.clone(), geometry.clone()).unwrap();
    let block = vec![7u8; 16 * 1024];

    // The first write creates the file, which is marked sparse before it.
    store.write_block(0, 0, &block).unwrap();
    let path = dir.join("big.bin");
    let attributes = std::fs::metadata(&path).unwrap().file_attributes();
    if attributes & SPARSE == 0 {
        // Not NTFS or ReFS: writing 50 GiB of zeros is not a test worth running.
        println!("skipped: the temp volume does not support sparse files");
        store.close_all();
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let last = geometry.piece_count - 1;
    let started = Instant::now();
    store.write_block(last, 0, &block).unwrap();
    store.sync_dirty().unwrap();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(1), "the write at the end took {took:?}");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), u64::from(last) * u64::from(piece_len) + block.len() as u64);
    assert_eq!(store.read_span(last, 0, block.len() as u32).unwrap(), block);
    store.close_all();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn written_files_are_dirty_until_synced() {
    let geometry = Geometry::new(
        16 * 1024,
        64 * 1024,
        vec![
            FileSpec { relative: "a.bin".into(), length: 32 * 1024, offset: 0 },
            FileSpec { relative: "b.bin".into(), length: 32 * 1024, offset: 32 * 1024 },
        ],
    );
    let dir = scratch("dirty");
    let store = PieceStore::new(dir.clone(), geometry).unwrap();
    assert_eq!(store.dirty_files(), 0);
    store.write_block(0, 0, &[1u8; 16 * 1024]).unwrap();
    store.write_block(3, 0, &[2u8; 16 * 1024]).unwrap();
    assert_eq!(store.dirty_files(), 2);
    // A closed handle is reopened for the sync.
    store.close_all();
    store.sync_dirty().unwrap();
    assert_eq!(store.dirty_files(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_free_space_of_the_download_volume_is_read() {
    let geometry = Geometry::new(16 * 1024, 16 * 1024, vec![FileSpec { relative: "x".into(), length: 16 * 1024, offset: 0 }]);
    let dir = scratch("free");
    let store = PieceStore::new(dir.clone(), geometry).unwrap();
    assert!(store.free_space().is_some_and(|free| free > 0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_full_disk_reads_as_disk_full() {
    let e = DiskError::DiskFull("D:\\x.bin".into());
    assert!(e.to_string().starts_with("disk full"), "{e}");
}
