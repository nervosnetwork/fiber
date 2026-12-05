#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

runs=${DST_RUNS:-0}
if [[ ! $runs =~ ^(0|[1-9][0-9]*)$ || $runs != "$((runs))" ]]; then
    echo "DST_RUNS must be a non-negative integer in Bash's integer range (0 runs indefinitely)" >&2
    exit 2
fi

profile=${DST_PROFILE:-release}
build_flags=()
case "$profile" in
    release) build_flags+=(--release) ;;
    debug) ;;
    *) echo "DST_PROFILE must be debug or release" >&2; exit 2 ;;
esac

jobs=${DST_JOBS:-1}
if [[ ! $jobs =~ ^[1-9][0-9]*$ || $jobs != "$((jobs))" ]]; then
    echo "DST_JOBS must be a positive integer in Bash's integer range" >&2
    exit 2
fi

declare -A children=()
build_pgid=
log_dir=
launching=0
interrupted=0
stop() {
    trap '' INT TERM
    if [[ -n $build_pgid ]]; then
        kill -TERM -- "-$build_pgid" 2>/dev/null || kill -TERM "$build_pgid" 2>/dev/null || true
        wait "$build_pgid" 2>/dev/null || true
    fi
    if ((${#children[@]})); then
        kill -TERM "${!children[@]}" 2>/dev/null || true
        wait "${!children[@]}" 2>/dev/null || true
    fi
    if [[ -n $log_dir ]]; then
        printf 'DST stopped. Logs: %s\n' "$log_dir" >&2
    fi
    exit "$interrupted"
}
interrupt() {
    interrupted=$1
    # Defer cleanup until the new PID has been recorded if a signal arrives during launch.
    if (( ! launching )); then
        stop
    fi
}
trap 'interrupt 130' INT
trap 'interrupt 143' TERM

target_dir=${CARGO_TARGET_DIR:-target}
launching=1
# Bash puts the background build and its compiler children in their own process group.
set -m
cargo build --locked --manifest-path tests/fiber-dst/Cargo.toml --target-dir "$target_dir" --bin fiber-dst "${build_flags[@]}" &
build_pgid=$!
set +m
launching=0
if ((interrupted)); then
    stop
fi
wait "$build_pgid"
build_pgid=

target_dir=$(cd "$target_dir" && pwd)
binary="$target_dir/$profile/fiber-dst"
log_root="$target_dir/dst"
mkdir -p "$log_root"
log_dir=$(mktemp -d "$log_root/run-XXXXXXXX")
printf 'DST logs: %s\n' "$log_dir"

started=0
passed=0
failures=0
startup_failed=0
while :; do
    while (( ! startup_failed && ${#children[@]} < jobs )) &&
        [[ $runs == 0 || $started != "$runs" ]]; do
        ((started += 1))
        log="$log_dir/$started.log"
        printf 'Run %d started (%s)\n' "$started" "$log"
        launching=1
        "$binary" random --payments "${DST_PAYMENTS:-128}" --phases "${DST_PHASES:-8}" --chaos >"$log" 2>&1 &
        children[$!]=$started
        launching=0
        if ((interrupted)); then
            stop
        fi
    done
    if ((${#children[@]} == 0)); then
        break
    fi

    # wait -n can skip a job that Bash already marked complete. Reap exited PIDs first.
    completed=
    for pid in "${!children[@]}"; do
        if ! kill -0 "$pid" 2>/dev/null; then
            completed=$pid
            break
        fi
    done
    status=0
    if [[ -z $completed ]]; then
        wait -n -p completed || status=$?
        if [[ -z ${completed:-} ]]; then
            for completed in "${!children[@]}"; do
                break
            done
            status=0
            wait "$completed" || status=$?
        fi
    else
        wait "$completed" || status=$?
    fi
    run=${children[$completed]}
    unset 'children[$completed]'

    log="$log_dir/$run.log"
    header=
    IFS= read -r header <"$log" || true
    if [[ $header != 'fiber-dst random '* ]]; then
        ((failures += 1))
        startup_failed=1
        printf 'Run %d stopped before selecting a seed (exit %d). Log: %s\n' "$run" "$status" "$log" >&2
    elif [[ $status == 0 ]]; then
        ((passed += 1))
        printf 'Run %d passed (%s)\n' "$run" "$header"
    else
        ((failures += 1))
        printf 'Run %d failed (exit %d). Log: %s\n' "$run" "$status" "$log" >&2
        printf 'Replay: %q %s\n' "$binary" "${header#fiber-dst }" >&2
    fi
done

printf 'DST finished. %d passed, %d failed. Logs: %s\n' "$passed" "$failures" "$log_dir"
[[ $failures == 0 ]]
