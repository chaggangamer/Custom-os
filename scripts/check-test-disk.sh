#!/bin/sh
# Run from the repository root after the kernel tests. Verifies that the
# write test left its position-dependent pattern in sector 100 of the
# disposable disk image, and that the read-only patterns in sectors 0 and 1
# are untouched. Fails on a fresh disk because sector 100 is still zeros.
set -eu
python3 - << 'PY'
import sys

data = open("kernel/.osdk/virtio-test.raw", "rb").read()

def sector(n):
    off = n * 512
    return data[off:off + 512]

# The pattern the kernel write test produces: byte i of sector 100 is
# (100 + i) modulo 256.
want = bytes((100 + i) % 256 for i in range(512))
if sector(100) != want:
    print("sector 100 does not hold the written pattern", file=sys.stderr)
    sys.exit(1)

if sector(0) != b"A" * 512 or sector(1) != b"B" * 512:
    print("read-only pattern sectors 0 and 1 were modified", file=sys.stderr)
    sys.exit(1)

print("disk image holds the written pattern and untouched neighbours")
PY
