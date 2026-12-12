#!/bin/sh
# Run from the repository root after the kernel tests. Builds the host-side
# checker and runs it on the disposable disk image, or on the image given as
# an argument. The checker shares kernel/src/test_disk_layout.rs with the
# kernel tests, so it expects exactly the sectors and patterns the tests
# write, and zero everywhere else. It fails on a fresh disk, where the
# written sectors still hold zeros.
set -eu
mkdir -p kernel/.osdk
rustc --edition 2024 -o kernel/.osdk/check-test-disk scripts/check-test-disk.rs
kernel/.osdk/check-test-disk "$@"
