# CUSTOM OS

A small operating system written in Rust, open source from the start, and built to grow: desktop first, with server and embedded uses in mind later.

The kernel is built on the [OSTD](https://github.com/asterinas/asterinas) framework, the same memory-safe foundation the Asterinas project uses. Unsafe code stays confined to that small, audited core; everything above it is ordinary safe Rust.

## Status

The kernel boots in QEMU, allocates heap and physical memory, runs tasks under a scheduler, and counts periodic timer interrupts. Drivers, a filesystem, and a desktop follow.

## Quick start

The full setup (Ubuntu 24.04 or WSL2, the pinned Rust nightly, one OVMF step) is in [docs/BUILD.md](docs/BUILD.md). The short version, from the repository root:

```
cd kernel
cargo osdk run
```

Expected output:

```
Hello world from guest kernel!
```

## Layout

```
kernel/    core kernel
drivers/   one crate per driver family
userland/  shell and base tools
boot/      bootloader glue and QEMU scripts
docs/      documentation
tests/     integration and boot tests
xtask/     build helpers
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Licensed under MIT; see [LICENSE](LICENSE).
