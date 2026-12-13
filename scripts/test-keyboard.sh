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
# The run happens inside kernel/, so the log path is kernel-relative there
# and repository-relative everywhere else.
RUN_LOG=.osdk/keyboard-run.log
CHECK_LOG=kernel/.osdk/keyboard-run.log
rm -f "$SOCKET"

cd kernel
# The QMP socket is created for this run only; normal runs stay unchanged.
cargo osdk run --qemu-args="-qmp unix:.osdk/qmp.sock,server=on,wait=off" \
    > "$RUN_LOG" 2>&1 &
run_pid=$!
cd ..

n=0
until grep -q "virtio-input waiting for a key" "$CHECK_LOG" 2>/dev/null; do
    sleep 0.2
    n=$((n + 1))
    if [ $n -gt 300 ]; then
        echo "KEY_INJECTION_FAILED: the waiting marker never appeared"
        kill "$run_pid" 2>/dev/null || true
        pkill -P "$run_pid" 2>/dev/null || true
        exit 1
    fi
done

if ! python3 -I scripts/send-key.py "$SOCKET" a; then
    echo "KEY_INJECTION_FAILED: the QMP injection failed"
    kill "$run_pid" 2>/dev/null || true
    pkill -P "$run_pid" 2>/dev/null || true
    exit 1
fi

n=0
until grep -q "virtio-input key pressed: a" "$CHECK_LOG" 2>/dev/null; do
    sleep 0.2
    n=$((n + 1))
    if [ $n -gt 50 ]; then
        echo "KEY_INJECTION_FAILED: the key never reached the kernel"
        kill "$run_pid" 2>/dev/null || true
        pkill -P "$run_pid" 2>/dev/null || true
        exit 1
    fi
done

n=0
until ! kill -0 "$run_pid" 2>/dev/null; do
    sleep 0.2
    n=$((n + 1))
    if [ $n -gt 150 ]; then
        kill "$run_pid" 2>/dev/null || true
        pkill -P "$run_pid" 2>/dev/null || true
        break
    fi
done

if grep -q "virtio-input key pressed: a" "$CHECK_LOG"; then
    echo "KEY_INJECTION_PASSED"
else
    echo "KEY_INJECTION_FAILED"
    exit 1
fi
