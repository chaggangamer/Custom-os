# Contributing

Thanks for helping build this project. A few ground rules keep it healthy.

## Ground rules

- Small changes, one purpose per change.
- The upstream repository stays small on purpose: it exists to be copied and extended in your own fork (see `docs/FORKING.md`). Propose an upstream feature only when it fits the current milestone list in `docs/ROADMAP.md`.
- Use the Rust toolchain described in `docs/BUILD.md` (the kernel builds on a pinned nightly; see `kernel/rust-toolchain.toml`). Run `cargo fmt` and `cargo clippy` before proposing a change; both must be clean.
- Every `unsafe` block needs a `// SAFETY:` comment explaining why it is sound, and lives in a small named module.
- Kernel changes must be tested in QEMU before they merge. A change that has not run is not done. The commands are in `docs/BUILD.md`: `cargo osdk test`, then `scripts/check-test-disk.sh` and `scripts/test-keyboard.sh`; CI runs the same checks on every push.
- Adding a driver? Start from the worked example in `kernel/src/virtio_blk.rs`; the README `Add a driver` section lists the invariants a new driver must keep.
- No telemetry, no network calls nobody asked for, no secrets or keys in the repository; use environment variables.
- Keep the repository lean: build output, disk images, and ISO files never get committed.
- Depend on few crates. Each new dependency gets a one-line justification in the change that adds it.

## Reporting problems

Open an issue with what you ran, what you expected, and what actually happened. Include the QEMU command and the last lines of serial output if the kernel misbehaves.
