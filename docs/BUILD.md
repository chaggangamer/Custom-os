# Building

This project is developed on Linux. On Windows, use WSL2 with Ubuntu 24.04 and build inside the WSL filesystem, not from a Windows-mounted path. Docker is a fallback, described at the end.

## 1. Install system packages (Ubuntu 24.04)

```
sudo apt update
sudo apt install -y build-essential grub-efi-amd64 grub-pc-bin grub2-common \
    mtools qemu-system-x86 ovmf xorriso
```

## 2. Install Rust and the OSDK tooling

```
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
cargo install cargo-osdk@0.19.0
```

## 3. Toolchains

The kernel builds on a pinned nightly release because the OSTD framework depends on nightly compiler features. The pin lives in `kernel/rust-toolchain.toml`. Install that toolchain with the components OSTD needs:

```
rustup toolchain install nightly-2026-07-21 \
    --profile minimal \
    --component rust-src,rustfmt,clippy
```

OSDK starts its builds from the workspace root with a clean environment, so the rustup default toolchain must be the nightly the kernel pins:

```
rustup default nightly-2026-07-21
```

Work that does not need the kernel toolchain can still use stable explicitly, for example `cargo +stable build`.

## Dependency versions

`cargo osdk build` and `cargo osdk test` build a generated workspace under
`kernel/target/osdk/` that carries no tracked lockfile, so they resolve the newest
compatible version of every transitive dependency at build time. `cargo osdk
clippy`, `cargo audit`, and `cargo deny` read `kernel/Cargo.lock`. The two
graphs can therefore drift when an upstream crate publishes a new compatible
version between commits. Dependencies whose build version must match the
audited one are pinned exactly in `kernel/Cargo.toml` (currently `unwinding`
and `zerocopy`); bump such a pin deliberately and re-run audit and deny with
it.

Both generated lockfiles are audited in CI with `cargo audit --file`.
`cargo deny` cannot run against the generated workspace: OSDK's template does
not set a licence for the synthesized `kernel-osdk-bin` crate, so the
licences check fails there for a structural reason rather than a dependency
one. `cargo deny` therefore stays on `kernel/Cargo.lock`.

## 4. One-time local firmware setup

The kernel boots through UEFI. QEMU needs the OVMF firmware code (read-only, from the system package) and a writable NVRAM copy per checkout:

```
mkdir -p kernel/.osdk
cp /usr/share/OVMF/OVMF_VARS_4M.fd kernel/.osdk/OVMF_VARS.fd
```

`kernel/.osdk/` is gitignored: each contributor creates their own copy. The disposable test disk script (section 5) also creates `kernel/.osdk`, so the directory may already exist on your checkout; the copy itself stays a one-time step per checkout.

## 5. Build, run and test

Running and testing the kernel uses a disposable test disk; run the script
from the repository root before each test session to get a freshly zeroed
disk with fixed test patterns in sectors 0 and 1. The kernel itself only
reads the disk, but the test suite writes into a few sectors of the image,
so it must stay a disposable file:

    ./scripts/create-test-disk.sh

Boot the demo from `kernel/`:

```
cd kernel
cargo osdk run
```

QEMU starts with a serial console. Expected output, with task progress lines
in between:

```
Hello world from guest kernel!
virtio-blk disk ready, 32768 sectors
```

The kernel exits QEMU cleanly by itself after printing.

The kernel test suite runs in QEMU the same way, still from `kernel/`:

```
cargo osdk test
```

A green run ends with `test result: ok. 39 passed; 0 failed; 0 filtered out.`

The test suite writes into a few sectors of the disposable disk. Back in the
repository root, this checks that every sector the tests write holds the
pattern they leave there, that sectors 0 and 1 are untouched, and that every
other sector is still zero. It builds a small host-side checker with rustc
first, and it fails on a disk the tests have not written to:

```
cd ..
./scripts/check-test-disk.sh
```

After `cargo osdk test`, `cargo osdk run` may boot the leftover test kernel instead of this demo — both behaviors have been observed, because the run and test builds share `kernel/target` and the run build can consider the shared image fresh. The keyboard handshake script touches the kernel source before its run to force a real demo relink for exactly this reason; for interactive use, run the demo before the tests, or delete `kernel/target` in between.

KVM is not required. If `/dev/kvm` is available on your machine, this runs faster:

```
cargo osdk run --qemu-args="-enable-kvm"
```

## 6. Cleaning up

The build tree under `kernel/target` grows to well over a gigabyte, and
`kernel/.osdk` holds the per-checkout OVMF copy, the test disk and the host
checker binary. None of it is tracked. To remove all of it:

```
./scripts/clean.sh
```

The script removes only build output and generated scratch files — never
source, docs or tracked configuration. Everything removed comes back through
the setup steps above and `scripts/create-test-disk.sh`. The tracked files are small (about 200 KB in
total), so a fresh clone is quick; only the build output is heavy.

## 7. Docker fallback

If WSL2 is not an option, the upstream Asterinas development image is expected to carry a matching toolchain and OVMF; this fallback has not been verified in this repository:

```
docker run -it -v "$PWD":/work -w /work asterinas/dev:0.19.0-20261012 \
    bash -c "cd kernel && cargo osdk run"
```

Verify the image's nightly pin against the 0.19.0 OSTD release this project builds against before relying on it.
