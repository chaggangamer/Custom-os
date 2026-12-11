#!/bin/sh
# Removes everything the build and the tests generate: the build tree under
# kernel/target (often well over a gigabyte) and the per-checkout scratch
# directory kernel/.osdk (OVMF NVRAM copy, test disk, host checker binary).
# Run from the repository root. Everything removed here comes back through
# the documented setup steps in docs/BUILD.md.
set -eu
cd kernel
rm -rf target .osdk
echo "removed kernel/target and kernel/.osdk"
