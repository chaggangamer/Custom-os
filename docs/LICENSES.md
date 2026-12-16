# Licences of reused code and projects

The framework CUSTOM OS builds on is recorded here; the licence allow-list in `kernel/deny.toml` is the authoritative check for everything in the dependency tree.

- Asterinas / OSTD (MPL-2.0): https://github.com/asterinas/asterinas
  The kernel is built on the OSTD framework; the framework remains upstream and MPL-2.0 governs it.
Projects whose code this one builds on are added here as they land; the direct dependencies themselves, with their justifications, live in `kernel/Cargo.toml`.
