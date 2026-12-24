#!/bin/sh
# Handshake test for the keyboard driver: runs the kernel, watches the
# serial log for the waiting marker, injects a key press and release
# through a QMP unix socket, and expects the kernel to print the key name
# it received. The socket and the log live in the gitignored kernel/.osdk/.
# Run from the repository root.
set -eu
cd kernel
[ -f .osdk/OVMF_VARS.fd ] || {
    echo "missing kernel/.osdk/OVMF_VARS.fd; see docs/BUILD.md"
    exit 1
}
cd ..
./scripts/create-test-disk.sh > /dev/null
SOCKET=kernel/.osdk/qmp.sock
# RUN_LOG is kernel-relative because the run starts after `cd kernel`;
# CHECK_LOG is repository-relative because the greps run from the root.
# Both spellings name the same file.
RUN_LOG=.osdk/keyboard-run.log
CHECK_LOG=kernel/.osdk/keyboard-run.log
rm -f "$SOCKET"
# On any exit — including Ctrl-C / TERM mid-boot — take the run's whole
# process group down (cargo and QEMU) and remove the socket.
trap 'rm -f "$SOCKET"' EXIT
trap 'kill_run; rm -f "$SOCKET"' INT TERM

# The run and test builds share kernel/target, so after a `cargo osdk test`
# the shared kernel image can be the ktest kernel while the run build still
# considers it fresh — its fingerprint stays valid because the output file
# is merely newer (observed: the handshake booted the ktest kernel and the
# waiting marker never appeared). Touching the kernel source forces a real
# demo relink for this run, whatever the artifact state is.
touch kernel/src/lib.rs

cd kernel
# setsid puts the run in its own process group, so a failure path can kill
# cargo and QEMU together. The QMP socket is created for this run only;
# normal runs stay unchanged.
setsid cargo osdk run --qemu-args="-qmp unix:.osdk/qmp.sock,server=on,wait=off" \
    > "$RUN_LOG" 2>&1 &
run_pid=$!
cd ..

inject() {
    # A failing injection is a verdict, not a set -e stop: the caller
    # decides whether to kill the run.
    python3 -I scripts/send-key.py "$SOCKET" a
}

kill_run() {
    kill -- "-$run_pid" 2>/dev/null || true
    kill "$run_pid" 2>/dev/null || true
}

n=0
marker_ts=0
until grep -q "virtio-input waiting for a key" "$CHECK_LOG" 2>/dev/null; do
    sleep 0.1
    n=$((n + 1))
    if [ $n -gt 2400 ]; then
        echo "KEY_INJECTION_FAILED: the waiting marker never appeared"
        kill_run
        exit 1
    fi
done
marker_ts=$(date +%s%N)

if ! inject; then
    echo "KEY_INJECTION_FAILED: the QMP injection failed"
    # The refused-connect failure mode observed on 2026-12-24 (marker seen,
    # healthy kernel run, ECONNREFUSED at connect) cannot be told apart from
    # a dead QEMU without evidence: whether the socket file still exists,
    # whether the run process is alive, and how long after the marker the
    # connect was attempted. Print all three before killing the run.
    ls -l "$SOCKET" 2>/dev/null || echo "QMP socket file missing"
    if kill -0 "$run_pid" 2>/dev/null; then
        echo "run process alive at failure"
    else
        echo "run process gone at failure"
    fi
    echo "connect attempted $(( ($(date +%s%N) - marker_ts) / 1000000 )) ms after the marker"
    kill_run
    exit 1
fi
inj_ts=$(date +%s%N)

# The kernel waits exactly one second and the injection already fires
# within ~100 ms of the marker, so a retry after a 2-second poll loop would
# land outside the window: there is no retry. The key must arrive from this
# single injection.
n=0
key_ts=0
until grep -q "virtio-input key pressed: a" "$CHECK_LOG" 2>/dev/null; do
    sleep 0.1
    n=$((n + 1))
    if [ $n -gt 40 ]; then
        echo "KEY_INJECTION_FAILED: the key never reached the kernel"
        kill_run
        exit 1
    fi
done
key_ts=$(date +%s%N)

n=0
until ! kill -0 "$run_pid" 2>/dev/null; do
    sleep 0.2
    n=$((n + 1))
    if [ $n -gt 150 ]; then
        kill_run
        break
    fi
done

if grep -q "virtio-input key pressed: a" "$CHECK_LOG"; then
    echo "timing: marker->injection $(( (inj_ts - marker_ts) / 1000000 )) ms, injection->key $(( (key_ts - inj_ts) / 1000000 )) ms"
    echo "KEY_INJECTION_PASSED"
else
    echo "KEY_INJECTION_FAILED"
    exit 1
fi
