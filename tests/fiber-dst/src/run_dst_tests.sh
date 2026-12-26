#!/usr/bin/env bash
set -euo pipefail

runner=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)/tools/run-dst.sh
scratch=$(mktemp -d)
runner_pid=
cleanup() {
    if [[ -n $runner_pid ]]; then
        if [[ -s $scratch/compiler.pid ]]; then
            local compiler_pid
            IFS= read -r compiler_pid <"$scratch/compiler.pid"
            kill -TERM "$compiler_pid" 2>/dev/null || true
        fi
        kill -TERM "$runner_pid" 2>/dev/null || true
        wait "$runner_pid" 2>/dev/null || true
    fi
    rm -rf -- "$scratch"
}
trap cleanup EXIT

cat >"$scratch/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ ${RUN_DST_TEST_BUILD:-0} == 1 ]] || exit 99
bash -c '
    terminate() {
        : >"$RUN_DST_TEST_DIR/compiler.terminated"
        exit 0
    }
    trap terminate TERM
    printf "%s\n" "$BASHPID" >"$RUN_DST_TEST_DIR/compiler.pid"
    while :; do sleep 1; done
' &
compiler=$!
# Like an interrupted build, Cargo waits for its compiler to shut down.
trap 'wait "$compiler" || true; exit 143' TERM
: >"$RUN_DST_TEST_DIR/cargo.ready"
wait "$compiler"
EOF
chmod +x "$scratch/cargo"
export PATH="$scratch:$PATH"
export DST_PROFILE=debug DST_JOBS=1
export RUN_DST_TEST_DIR="$scratch" CARGO_TARGET_DIR="$scratch/target"

status=0
DST_RUNS=9223372036854775808 bash "$runner" >"$scratch/runner.log" 2>&1 || status=$?
if [[ $status != 2 ]]; then
    printf 'Expected DST_RUNS overflow to exit 2, got %s\n' "$status" >&2
    exit 1
fi

DST_RUNS=1 RUN_DST_TEST_BUILD=1 bash "$runner" >"$scratch/runner.log" 2>&1 &
runner_pid=$!
for ((attempt = 0; attempt < 100; attempt++)); do
    if [[ -s $scratch/compiler.pid && -f $scratch/cargo.ready ]]; then
        break
    fi
    sleep 0.05
done
if [[ ! -s $scratch/compiler.pid || ! -f $scratch/cargo.ready ]]; then
    cat "$scratch/runner.log" >&2
    printf 'Mock compiler did not start\n' >&2
    exit 1
fi

kill -TERM "$runner_pid"
for ((attempt = 0; attempt < 100; attempt++)); do
    if [[ -f $scratch/compiler.terminated ]] && ! kill -0 "$runner_pid" 2>/dev/null; then
        break
    fi
    sleep 0.05
done
if [[ ! -f $scratch/compiler.terminated ]] || kill -0 "$runner_pid" 2>/dev/null; then
    cat "$scratch/runner.log" >&2
    printf 'SIGTERM did not terminate the compiler and runner\n' >&2
    exit 1
fi
status=0
wait "$runner_pid" || status=$?
runner_pid=
if [[ $status != 143 ]]; then
    printf 'Expected the interrupted build to exit 143, got %s\n' "$status" >&2
    exit 1
fi
printf 'Runner build SIGTERM and DST_RUNS overflow checks passed\n'
