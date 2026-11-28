#!/bin/sh
# Run from the repository root. Creates a freshly zeroed 16 MiB disposable
# raw disk for QEMU tests on every run.
set -eu
cd kernel
mkdir -p .osdk
dd if=/dev/zero of=.osdk/virtio-test.raw bs=1M count=16
