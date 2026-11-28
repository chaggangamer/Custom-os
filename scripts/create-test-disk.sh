#!/bin/sh
# Run from the repository root. Creates a freshly zeroed 16 MiB disposable
# raw disk for QEMU tests on every run, then writes fixed non-zero patterns
# into sectors 0 and 1 for the kernel read tests.
set -eu
cd kernel
mkdir -p .osdk
dd if=/dev/zero of=.osdk/virtio-test.raw bs=1M count=16
tr '\000' 'A' < /dev/zero | dd of=.osdk/virtio-test.raw bs=512 count=1 seek=0 conv=notrunc status=none
tr '\000' 'B' < /dev/zero | dd of=.osdk/virtio-test.raw bs=512 count=1 seek=1 conv=notrunc status=none
