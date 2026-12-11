// Sectors and byte patterns that the kernel tests write to the disposable
// test disk, and what the image must hold once the tests have run. The
// kernel tests include this file from kernel/src/virtio_blk.rs, and the
// host-side checker scripts/check-test-disk.rs includes it too, so neither
// side can hold a different idea of the layout. It must stay free of crate
// dependencies and inner attributes to keep working in both places.

/// Sectors that scripts/create-test-disk.sh fills with fixed patterns. No
/// test may write them.
pub const PATTERN_SECTORS: [u64; 2] = [0, 1];

/// Sector written by the write-and-read-back test.
pub const ROUND_TRIP_SECTOR: u64 = 100;

/// Sector written by the test that checks that its two neighbours stay
/// untouched.
pub const NEIGHBOUR_TEST_SECTOR: u64 = 110;

/// Sectors used by the mixed read/write test.
pub const MIX_SECTORS: [u64; 2] = [104, 105];

/// How many times the mixed test writes each of its sectors.
pub const MIX_PASSES: usize = 20;

/// Byte `i` of the block a test writes to `sector` on its `pass`-th write.
/// The pass changes the pattern every time, so a read that returns an older
/// write is caught.
pub fn pattern_byte(sector: u64, pass: usize, i: usize) -> u8 {
    (sector as usize + i + 5 * pass) as u8
}

/// Every sector the kernel tests write, on a disk of `capacity` sectors. The
/// test for out-of-range writes uses the last one.
pub fn written_sectors(capacity: u64) -> [u64; 5] {
    [
        ROUND_TRIP_SECTOR,
        NEIGHBOUR_TEST_SECTOR,
        MIX_SECTORS[0],
        MIX_SECTORS[1],
        capacity - 1,
    ]
}

/// Fills `block` with what the image must hold in `sector` once all the
/// tests have run, and says whether the tests write that sector at all.
/// `sector` must be smaller than `capacity`.
pub fn expected_block(sector: u64, capacity: u64, block: &mut [u8]) -> bool {
    let pass = if MIX_SECTORS.contains(&sector) {
        MIX_PASSES - 1
    } else if written_sectors(capacity).contains(&sector) {
        0
    } else {
        return false;
    };
    for (i, byte) in block.iter_mut().enumerate() {
        *byte = pattern_byte(sector, pass, i);
    }
    true
}
