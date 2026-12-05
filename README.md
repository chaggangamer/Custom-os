# CUSTOM OS

A small operating system written in Rust, open source from the start, and built to grow: desktop first, with server and embedded uses in mind later.

The kernel is built on the [OSTD](https://github.com/asterinas/asterinas) framework, the same memory-safe foundation the Asterinas project uses. Unsafe code stays confined to that small, audited core; everything above it is ordinary safe Rust.

## Status

The kernel boots in QEMU, allocates heap and physical memory, runs tasks under a scheduler, and counts periodic timer interrupts. A virtio block driver reads and writes single sectors of a test disk: the kernel itself only reports the disk size at boot, and the tests do the reading and writing. A keyboard driver, networking, a filesystem, and a desktop are still to come.

## Quick start

The full setup (Ubuntu 24.04 or WSL2, the pinned Rust nightly, one OVMF step) is in [docs/BUILD.md](docs/BUILD.md). The short version, from the repository root:

```
./scripts/create-test-disk.sh
cd kernel
cargo osdk run
```

Expected output, with task progress lines in between:

```
Hello world from guest kernel!
virtio-blk disk ready, 32768 sectors
```

## Layout

```
kernel/    core kernel
scripts/   helper scripts for building and testing
docs/      documentation
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Licensed under MIT; see [LICENSE](LICENSE).
