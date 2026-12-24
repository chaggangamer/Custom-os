#!/bin/sh
# Copies the repository to a scratch directory, applies the renames listed
# in docs/FORKING.md with a placeholder name, and builds the kernel there,
# so the guide cannot drift from what actually works. The scratch directory
# must not exist and is left behind for inspection.
# Usage: scripts/check-fork-rename.sh SCRATCH-DIRECTORY
set -eu
scratch="$1"
if [ -e "$scratch" ]; then
    echo "$scratch already exists; remove it or pass another path" >&2
    exit 1
fi
mkdir -p "$scratch"
git archive HEAD | tar -x -C "$scratch"
cd "$scratch"

sed -i "s/CUSTOM OS/MY OS/g" README.md LICENSE docs/LICENSES.md
sed -i "s/Hello world from guest kernel!/Hello world from MY OS!/" kernel/src/lib.rs
sed -i "s/^name = \"kernel\"/name = \"my-os\"/" kernel/Cargo.toml

echo "== leftover occurrences of the old name (docs/FORKING.md, assets/logo.svg and this script are expected)"
grep -rni "custom os" . --exclude-dir=.git --exclude-dir=target | cut -c1-100

cd kernel
echo "== building the renamed copy"
if timeout 1500 cargo osdk build > build.out 2>&1; then
    echo "FORK_RENAME_CHECK_PASSED"
    exit 0
fi
tail -n 20 build.out
echo "FORK_RENAME_CHECK_FAILED"
exit 1
