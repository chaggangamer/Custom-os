# Roadmap

Milestones in order. A milestone moves to "done" only when it runs in QEMU on this repository; anything not yet running is planned, not done.

1. **Repository and toolchain** — done: MIT licence, contributing guide, and CI running build, format, clippy, dependency audit and licence checks.
2. **Boot** — done: the kernel boots in QEMU through GRUB and UEFI, prints over the serial console, and exits cleanly.
3. **Memory, scheduler, interrupts** — done: the kernel allocates heap and physical memory through the allocator crates OSDK ships, runs worker tasks under the framework scheduler, and counts periodic timer interrupts.
4. **Drivers** — in progress: a virtio block driver reads and writes single sectors in QEMU. A virtio input (keyboard) driver runs against an attached `virtio-keyboard-pci`: discovery, configuration reads, event-queue setup and key delivery (injected through QMP) are all exercised in QEMU. The network driver is not started, so the milestone stays open.
5. **Filesystem and shell** — planned: a small filesystem and a userspace shell to run commands.
6. **Graphics** — planned: a framebuffer text console; a full desktop is a stretch goal and may not be realistic soon.
7. **Real hardware** — planned: boot on a real machine, an installer, an ISO release, and complete documentation.

Kernel work uses the pinned nightly toolchain in `kernel/rust-toolchain.toml`; CI runs every step — including the host-side checker — on that same pinned nightly. See docs/BUILD.md to build, docs/ARCHITECTURE.md for how the pieces fit.
