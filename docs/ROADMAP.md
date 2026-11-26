# Roadmap

Milestones in order. A milestone moves to "done" only when it runs in QEMU on this repository; anything not yet running is planned, not done.

1. **Repository and toolchain** — done: MIT licence, contributing guide, and CI running build, format, clippy, dependency audit and licence checks.
2. **Boot** — done: the kernel boots in QEMU through GRUB and UEFI, prints over the serial console, and exits cleanly.
3. **Memory, scheduler, interrupts** — next: kernel heap allocation, a few tasks running under a scheduler, and a timer interrupt, built on the mechanisms the OSTD framework provides.
4. **Drivers** — planned: keyboard, disk and network over virtio in QEMU.
5. **Filesystem and shell** — planned: a small filesystem and a userspace shell to run commands.
6. **Graphics** — planned: a framebuffer text console; a full desktop is a stretch goal and may not be realistic soon.
7. **Real hardware** — planned: boot on a real machine, an installer, an ISO release, and complete documentation.

Kernel work uses the pinned nightly toolchain in `kernel/rust-toolchain.toml`; everything else uses the latest stable Rust. See docs/BUILD.md to build, docs/ARCHITECTURE.md for how the pieces fit.
