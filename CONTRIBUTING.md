# Contributing

Thanks for helping build this project. A few ground rules keep it healthy.

## Ground rules

- Small changes, one purpose per change.
- Use the Rust toolchain described in `docs/BUILD.md` (the kernel builds on a pinned nightly; see `kernel/rust-toolchain.toml`). Run `cargo fmt` and `cargo clippy` before proposing a change; both must be clean.
- Every `unsafe` block needs a `// SAFETY:` comment explaining why it is sound, and lives in a small named module.
- Kernel changes must be tested in QEMU before they merge. A change that has not run is not done.
- No telemetry, no network calls nobody asked for, no secrets or keys in the repository; use environment variables.
- Keep the repository lean: build output, disk images, and ISO files never get committed; releases carry them as compressed assets.
- Depend on few crates. Each new dependency gets a one-line justification in the change that adds it.

## Reporting problems

Open an issue with what you ran, what you expected, and what actually happened. Include the QEMU command and the last lines of serial output if the kernel misbehaves.
