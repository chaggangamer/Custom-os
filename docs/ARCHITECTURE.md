# Architecture

One kernel crate, written without `unsafe`, built on a framework that supplies what it needs through safe APIs.

## The shape

```
+------------------------------------------+
| kernel crate (this repository)           |
| safe Rust, #![deny(unsafe_code)]         |
+------------------------------------------+
| OSTD framework and other dependencies    |
| contain unsafe; not audited here         |
+------------------------------------------+
| hardware (QEMU or a real machine)        |
+------------------------------------------+
```

OSTD is the OS-development framework from the Asterinas project. It handles boot, memory management, interrupts and I/O, and this repository uses it only through safe APIs: the kernel crate compiles with `#![deny(unsafe_code)]`, so it contains no `unsafe` of its own. That is the property this project builds on. The dependencies, OSTD included, do contain `unsafe`; this project has not audited them.

## Boot path

1. OSDK assembles a GRUB rescue ISO from the built kernel.
2. QEMU boots it through OVMF (UEFI), as configured in `kernel/OSDK.toml`.
3. GRUB loads the kernel through the multiboot2 protocol.
4. OSTD initializes memory, the console and interrupts, then calls the kernel entry point.
5. `kernel_main` runs; it checks the heap, then hands off to a demo task that spawns worker tasks, counts timer interrupts, probes the virtio block and keyboard devices (the one-second key wait is the handshake point for `scripts/test-keyboard.sh`), and powers off.

## Why Rust

A kernel cannot afford a garbage collector, and memory-safety bugs are widely reported as the dominant class of kernel vulnerabilities. Rust offers both: systems-level control with no runtime, and compile-time memory safety. The kernel crate itself contains no `unsafe` (`#![deny(unsafe_code)]`), so there is none of it to review inside this repository; what the dependencies do is a separate matter.

## Why OSTD instead of a from-scratch kernel

Writing a kernel from zero means rewriting boot, memory management and driver plumbing before any real feature exists. Building on Redox would mean maintaining a fork of a complete operating system. OSTD sits in the middle: a published, actively developed framework (multi-architecture: x86-64, RISC-V, LoongArch, AArch64) where our work starts at the system itself.

## Layout

| Path | Purpose |
|---|---|
| `kernel/` | the kernel crate (currently the only kernel code) |
| `scripts/` | disk setup, host-side disk check, keyboard handshake, fork-rename check, clean |
| `drivers/`, `userland/`, `boot/`, `tests/`, `xtask/` | arrive with later milestones |
| `docs/` | documentation for users and contributors |

## Licences

This project is MIT-licensed. The OSTD framework and its dependencies remain under their own licences (MPL-2.0 for OSTD); see `docs/LICENSES.md`.
