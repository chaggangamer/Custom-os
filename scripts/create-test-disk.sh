#!/bin/sh
# Run from the repository root. Creates a disposable raw disk for QEMU tests.
set -eu
cd kernel
mkdir -p .osdk
truncate -s 16M .osdk/virtio-test.raw
