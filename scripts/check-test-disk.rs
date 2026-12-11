//! Checks the disposable test disk image after the kernel tests have run.
//! scripts/check-test-disk.sh builds and runs it. The sectors and byte
//! patterns come from kernel/src/test_disk_layout.rs, the file the kernel
//! tests use as well, so this expects exactly what the tests write. It fails
//! on a fresh disk, where the written sectors still hold zeros.

include!("../kernel/src/test_disk_layout.rs");

const SECTOR_SIZE: usize = 512;
const IMAGE: &str = "kernel/.osdk/virtio-test.raw";
// What scripts/create-test-disk.sh writes into the pattern sectors.
const PATTERN_FILLS: [u8; 2] = [b'A', b'B'];

fn main() {
    let image = std::fs::read(IMAGE).unwrap_or_else(|e| {
        eprintln!("cannot read {IMAGE}: {e}");
        std::process::exit(1);
    });
    if image.is_empty() || !image.len().is_multiple_of(SECTOR_SIZE) {
        eprintln!("{IMAGE} is not a whole number of {SECTOR_SIZE}-byte sectors");
        std::process::exit(1);
    }
    let capacity = (image.len() / SECTOR_SIZE) as u64;
    let sector = |n: u64| &image[n as usize * SECTOR_SIZE..(n as usize + 1) * SECTOR_SIZE];

    for (n, fill) in PATTERN_SECTORS.iter().zip(PATTERN_FILLS) {
        if sector(*n) != [fill; SECTOR_SIZE] {
            eprintln!("sector {n} no longer holds its fixed pattern");
            std::process::exit(1);
        }
    }

    let mut checked = 0;
    for n in 0..capacity {
        let mut expected = [0u8; SECTOR_SIZE];
        if !expected_block(n, capacity, &mut expected) {
            continue;
        }
        let actual = sector(n);
        match actual.iter().zip(expected.iter()).position(|(a, e)| a != e) {
            None => checked += 1,
            Some(i) => {
                eprintln!(
                    "sector {n} does not hold the pattern the tests write: byte {i} is {:#04x}, expected {:#04x}",
                    actual[i], expected[i]
                );
                std::process::exit(1);
            }
        }
    }
    println!(
        "disk image holds the patterns of {checked} written sectors, and the fixed patterns are untouched"
    );
}
