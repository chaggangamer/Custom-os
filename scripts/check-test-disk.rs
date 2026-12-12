//! Checks the disposable test disk image after the kernel tests have run.
//! scripts/check-test-disk.sh builds and runs it. The sectors and byte
//! patterns come from kernel/src/test_disk_layout.rs, the file the kernel
//! tests use as well, so this expects exactly what the tests write. It fails
//! on a fresh disk, where the written sectors still hold zeros. Every sector
//! that is neither a pattern sector nor a written one must still be zero, so
//! a write that lands on the wrong sector is caught too. The image to check
//! can be given as an argument; without one the disposable image is read.

include!("../kernel/src/test_disk_layout.rs");

const SECTOR_SIZE: usize = 512;
const DEFAULT_IMAGE: &str = "kernel/.osdk/virtio-test.raw";
// What scripts/create-test-disk.sh writes into the pattern sectors.
const PATTERN_FILLS: [u8; 2] = [b'A', b'B'];

fn main() {
    let image_path = match std::env::args_os().nth(1) {
        Some(path) => path,
        None => DEFAULT_IMAGE.into(),
    };
    let shown = image_path.to_string_lossy();
    let image = std::fs::read(&image_path).unwrap_or_else(|e| {
        eprintln!("cannot read {shown}: {e}");
        std::process::exit(1);
    });
    if image.is_empty() || !image.len().is_multiple_of(SECTOR_SIZE) {
        eprintln!("{shown} is not a whole number of {SECTOR_SIZE}-byte sectors");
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
    let mut untouched = 0;
    for n in 0..capacity {
        // The pattern sectors were checked above.
        if PATTERN_SECTORS.contains(&n) {
            continue;
        }
        let actual = sector(n);
        let mut expected = [0u8; SECTOR_SIZE];
        if !expected_block(n, capacity, &mut expected) {
            // Neither a pattern sector nor a written one, so it must still
            // be as the fresh disk left it.
            if let Some(i) = actual.iter().position(|b| *b != 0) {
                eprintln!(
                    "sector {n} is never written, but byte {i} is {:#04x}",
                    actual[i]
                );
                std::process::exit(1);
            }
            untouched += 1;
            continue;
        }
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
        "disk image holds the patterns of {checked} written sectors, the fixed patterns are untouched, and {untouched} other sectors are still zero"
    );
}
