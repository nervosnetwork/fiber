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
defer_stop=0
interrupted=0
failures=0
startup_failed=0

summarize() {
    local results=/dev/null quoted_binary=
    if [[ -n $log_dir && -f $log_dir/results ]]; then
        results="$log_dir/results"
        printf -v quoted_binary '%q' "$binary"
    fi
    LC_ALL=C DST_SUMMARY_LOG_DIR="$log_dir" DST_SUMMARY_BINARY="$quoted_binary" awk '
        function rank_hits(label, direction,    i, key, best, listed) {
            for (i = 1; i <= 5; i++) {
                best = ""
                for (key in hits) {
                    if (!(key in listed) && (best == "" ||
                        direction * hits[key] > direction * hits[best] ||
                        (hits[key] == hits[best] && key < best))) {
                        best = key
                    }
                }
                if (best == "") break
                if (i == 1) printf "  %s", label
                printf " %s=%.0f", best, hits[best]
                listed[best] = 1
            }
            if (i > 1) printf "\n"
        }
        $2 == "pass" {
            passed++
            log_path = ENVIRON["DST_SUMMARY_LOG_DIR"] "/" $1 ".log"
            gaps = 0
            while ((getline line < log_path) > 0) {
                if (line ~ /^driver \+[^ ]+ random coverage_gaps zero_hit_probes=\[/) {
                    gaps = (line ~ /zero_hit_probes=\[\]$/) ? 1 : 2
                } else if (line ~ /^driver \+[^ ]+ random coverage /) {
                    n = split(line, fields, " ")
                    for (i = 1; i <= n; i++) {
                        if (fields[i] ~ /^(swarm_profile|pause|chaos):[^=]+=[0-9]+$/) {
                            split(fields[i], pair, "=")
                            hits[pair[1]] += pair[2]
                        }
                    }
                }
            }
            close(log_path)
            coverage[gaps]++
        }
        $2 == "fail" {
            failed++
            log_path = ENVIRON["DST_SUMMARY_LOG_DIR"] "/" $1 ".log"
            header = cause = panic = error = ""
            in_causes = 0
            while ((getline line < log_path) > 0) {
                if (line ~ /^fiber-dst random [0-9]+ / && header == "") {
                    header = substr(line, length("fiber-dst random ") + 1)
                } else if (line ~ /^(thread .* )?panicked at /) {
                    sub(/^.*panicked at /, "panicked at ", line)
                    panic = line
                } else if (line ~ /^[[:space:]]*Caused by:/) {
                    sub(/^[[:space:]]*Caused by:[[:space:]]*/, "", line)
                    cause = line
                    in_causes = 1
                } else if (in_causes && line ~ /^[[:space:]]+[^[:space:]]/) {
                    if (cause == "" || line ~ /^[[:space:]]+[0-9]+: /) {
                        sub(/^[[:space:]]+([0-9]+: )?/, "", line)
                        cause = line
                    }
                } else if (line ~ /[^[:space:]]/) {
                    in_causes = 0
                    if (line ~ /^Error: / && error == "") error = line
                }
            }
            close(log_path)
            # Injected storage faults can panic and recover before the terminal error.
            root = cause != "" ? cause : (error != "" ? error : panic)
            if (root == "") {
                root = (header == "" ? "No seed selected (exit " $3 ")" : "Exit " $3)
            }
            if (++counts[root] == 1) roots[++clusters] = root
            if (counts[root] == 1 || (commands[root] == "" && header != "")) {
                examples[root] = log_path
                commands[root] = header
            }
        }
        END {
            total = passed + failed
            printf "DST summary: %d completed, %d passed, %d failed (%.1f%% passed)\n",
                total, passed, failed, total ? 100 * passed / total : 0
            if (clusters) print "Failure clusters:"
            for (i = 1; i <= clusters; i++) {
                root = roots[i]
                printf "  %d x %s\n    Log: %s\n", counts[root], root, examples[root]
                if (commands[root] != "") {
                    binary = ENVIRON["DST_SUMMARY_BINARY"]
                    printf "    Replay: %s random %s\n", binary, commands[root]
                    printf "    Shrink: %s shrink %s\n", binary, commands[root]
                } else {
                    print "    Replay: unavailable (no seed recorded)"
                    print "    Shrink: unavailable (no seed recorded)"
                }
            }
            printf "Coverage (passed runs): zero_hit_probes=[] %d, non-empty %d, missing %d\n",
                coverage[1], coverage[2], coverage[0]
            rank_hits("Top hits:", 1)
            rank_hits("Bottom hits:", -1)
        }
    ' "$results" >&2
}

record_result() {
    local pid=$1 status=$2 run log header=
    run=${children[$pid]}
    unset 'children[$pid]'
    log="$log_dir/$run.log"
    IFS= read -r header <"$log" || true
    if [[ $header != 'fiber-dst random '* ]]; then
        ((failures += 1))
        startup_failed=1
        printf '%d fail %d\n' "$run" "$status" >>"$log_dir/results"
        printf 'Run %d stopped before selecting a seed (exit %d). Log: %s\n' "$run" "$status" "$log" >&2
    elif [[ $status == 0 ]]; then
        printf '%d pass %d\n' "$run" "$status" >>"$log_dir/results"
        printf 'Run %d passed (%s)\n' "$run" "$header"
    else
        ((failures += 1))
        printf '%d fail %d\n' "$run" "$status" >>"$log_dir/results"
        printf 'Run %d failed (exit %d). Log: %s\n' "$run" "$status" "$log" >&2
        printf 'Replay: %q %s\n' "$binary" "${header#fiber-dst }" >&2
    fi
}

stop() {
    local pid status
    trap '' INT TERM
    if [[ -n $build_pgid ]]; then
        kill -TERM -- "-$build_pgid" 2>/dev/null || kill -TERM "$build_pgid" 2>/dev/null || true
        wait "$build_pgid" 2>/dev/null || true
    fi
    # Count children that exited before shutdown. Canceled runs have no result.
    for pid in "${!children[@]}"; do
        if ! kill -0 "$pid" 2>/dev/null; then
            status=0
            wait "$pid" || status=$?
            record_result "$pid" "$status"
        fi
    done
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
    # Keep child registration and result recording consistent across signals.
    if (( ! defer_stop )); then
        stop
    fi
}
trap 'interrupt 130' INT
trap 'interrupt 143' TERM
trap 'summarize || true' EXIT

target_dir=${CARGO_TARGET_DIR:-target}
defer_stop=1
# Bash puts the background build and its compiler children in their own process group.
set -m
cargo build --locked --manifest-path tests/fiber-dst/Cargo.toml --target-dir "$target_dir" --bin fiber-dst "${build_flags[@]}" &
build_pgid=$!
set +m
defer_stop=0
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
while :; do
    while (( ! startup_failed && ${#children[@]} < jobs )) &&
        [[ $runs == 0 || $started != "$runs" ]]; do
        ((started += 1))
        log="$log_dir/$started.log"
        printf 'Run %d started (%s)\n' "$started" "$log"
        defer_stop=1
        "$binary" random --payments "${DST_PAYMENTS:-128}" --phases "${DST_PHASES:-8}" --chaos "$@" >"$log" 2>&1 &
        children[$!]=$started
        defer_stop=0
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
    defer_stop=1
    if ((interrupted)); then
        stop
    fi
    if [[ -z $completed ]]; then
        wait -n -p completed || status=$?
    else
        wait "$completed" || status=$?
    fi
    if [[ -n ${completed:-} ]]; then
        record_result "$completed" "$status"
    fi
    defer_stop=0
    if ((interrupted)); then
        stop
    fi
done

printf 'DST finished. Logs: %s\n' "$log_dir"
[[ $failures == 0 ]]
