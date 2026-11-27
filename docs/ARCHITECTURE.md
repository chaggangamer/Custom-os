# Architecture

One kernel crate, built on a framework that keeps the unsafe code out of our hands.

## The shape

```
+------------------------------------------+
| kernel crate (this repository)           |
| safe Rust, #![deny(unsafe_code)]         |
+------------------------------------------+
| OSTD framework (upstream dependency)     |
| all unsafe Rust lives here, audited      |
+------------------------------------------+
| hardware (QEMU or a real machine)        |
+------------------------------------------+
```

OSTD is the OS-development framework from the Asterinas project. It owns every piece of code that needs `unsafe` (boot, page tables, interrupts, I/O ports) and exposes safe abstractions on top. Code above OSTD cannot introduce memory-unsafety the compiler cannot see, which is the property we build the whole system on.

## Boot path

1. OSDK assembles a GRUB rescue ISO from the built kernel.
2. QEMU boots it (SeaBIOS by default; UEFI images are supported by OSDK).
3. GRUB loads the kernel through the multiboot2 protocol.
4. OSTD initializes memory, the console and interrupts, then calls the kernel entry point.
5. `kernel_main` runs; it checks the heap, then hands off to a demo task that spawns worker tasks and counts timer interrupts before powering off.

## Why Rust

A kernel cannot afford a garbage collector, and C's lack of memory safety is the dominant source of kernel vulnerabilities. Rust offers both: systems-level control with no runtime, and compile-time memory safety. Code that must be unsafe is confined to the framework below, so the safety argument stays small and reviewable.

## Why OSTD instead of a from-scratch kernel

Writing a kernel from zero means rewriting boot, memory management and driver plumbing before any real feature exists. Building on Redox would mean maintaining a fork of a complete operating system. OSTD sits in the middle: a published, actively developed framework (multi-architecture: x86-64, RISC-V, LoongArch, AArch64) where our work starts at the system itself.

## Layout

| Path | Purpose |
|---|---|
| `kernel/` | the kernel crate (currently the only code) |
| `drivers/`, `userland/`, `boot/`, `tests/`, `xtask/` | arrive with later milestones |
| `docs/` | documentation for users and contributors |

## Licences

This project is MIT-licensed. The OSTD framework and its dependencies remain under their own licences (MPL-2.0 for OSTD); see `docs/LICENSES.md`.
