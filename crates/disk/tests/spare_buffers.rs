//! Spare piece buffers are process-wide, so this test has a binary of its
//! own: sibling tests opening pieces in parallel would take or add spares
//! under it (NFR-5, NFR-11).

use underpass_disk::{FileSpec, Geometry, PieceAssembler};
use std::path::PathBuf;

#[test]
fn a_finished_piece_buffer_is_reused_and_released_when_idle() {
    let budget = underpass_budget::Budget::leaked(underpass_budget::Limits::default());
    let g = Geometry::new(
        16 * 1024,
        64 * 1024,
        vec![FileSpec {
            relative: PathBuf::from("a"),
            length: 64 * 1024,
            offset: 0,
        }],
    );
    drop(PieceAssembler::begin_with(budget, &g, 0, 16 * 1024).unwrap());
    assert_eq!(underpass_disk::spare_buffer_bytes(), 16_384, "the buffer was kept");
    let asm = PieceAssembler::begin_with(budget, &g, 1, 16 * 1024).unwrap();
    assert!(!asm.is_complete(), "a reused buffer starts empty");
    assert_eq!(asm.bytes(), &[0u8; 16_384][..], "and zeroed");
    assert_eq!(underpass_disk::spare_buffer_bytes(), 0, "the spare was taken");
    drop(asm);
    underpass_disk::release_spare_buffers();
    assert_eq!(underpass_disk::spare_buffer_bytes(), 0);
}
