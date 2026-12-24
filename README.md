![CUSTOM OS logo](assets/logo.svg)

# CUSTOM OS

A small operating system written in Rust on the [OSTD](https://github.com/asterinas/asterinas) framework. It boots in QEMU today, and the repository is meant to be copied: [docs/FORKING.md](docs/FORKING.md) explains how to make it yours.

## What works in QEMU today

- Boots through GRUB and UEFI and exits cleanly.
- Allocates physical frames and heap, runs worker tasks under the scheduler, and counts timer interrupts.
- A virtio block driver over PCI: the kernel reports the disk size at boot, and the test suite reads and writes single 512-byte sectors and asks the device to flush, all on a disposable disk image.
- A virtio input (keyboard) driver over PCI, running against the attached `virtio-keyboard-pci`: discovery, the configuration reads (device name, key support), the event-queue setup and key delivery are all exercised in QEMU — `scripts/test-keyboard.sh` injects the letter `a` through a QMP socket and the kernel prints the key name it received. The boot demo waits one bounded second for a key and continues either way. The device is attached in `kernel/OSDK.toml`.
- A kernel test suite that runs in QEMU under `cargo osdk test`.

Not started yet: network, filesystem, shell.

## Quick start

The one-time setup, the build commands and the run/test commands are all in [docs/BUILD.md](docs/BUILD.md): create the disposable test disk, copy the OVMF NVRAM file (the disk script creates `kernel/.osdk`, which that copy needs), then `cargo osdk run` and `cargo osdk test` from `kernel/`.

## Repository layout

```
kernel/    the kernel: boot demo, virtio block and input drivers, tests
scripts/   disk setup, host-side disk check, keyboard injection handshake,
           fork rename check, clean
docs/      build, architecture, roadmap, forking, licences
.github/   CI: build, tests, disk check, keyboard handshake, fmt, clippy,
           cargo audit, cargo deny
```

## Make it yours

Copy the repository and rename it. [docs/FORKING.md](docs/FORKING.md) lists every place to change, and `scripts/check-fork-rename.sh` proves a renamed copy still builds.

## Add a driver

`kernel/src/virtio_blk.rs` is the worked example: a device found over PCI, every device-supplied value checked before use, one request in flight, bounded waits, and tests next to the code. A new driver follows the same shape in its own module on the shared `virtio_pci` transport; `kernel/src/virtio_input.rs` is a second instance of that shape.

## Checks

Every push runs the kernel build, the QEMU test suite, the host-side disk check, the keyboard injection handshake, formatting, clippy, cargo audit (known RustSec advisories, against the project and against the lockfiles the kernel builds generate) and cargo deny (licences, bans, sources) in GitHub Actions. The kernel crate itself denies `unsafe_code`.

## Roadmap and contributing

Where this is going: [docs/ROADMAP.md](docs/ROADMAP.md). Contributions: [CONTRIBUTING.md](CONTRIBUTING.md). MIT; see [LICENSE](LICENSE).
