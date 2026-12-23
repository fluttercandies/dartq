# rss-watch.sh — an RSS watchdog for one command's process tree (sourced).
#
# rss_watch CAP_KIB LOG CMD... runs CMD with its output (stderr merged)
# appended to LOG and on stdout, samples the resident memory of CMD and every
# descendant every half second, and kills the whole tree once the sum
# passes CAP_KIB. It returns CMD's exit status, or 137 after a kill, and
# ends LOG with one `peak_rss_kib=N` line and one `exit=N` line (plus
# `WATCHDOG_KILL cap_kib=N` before them after a kill).
#
# Portable over macOS and Linux: one `ps -A` per sample (pid, ppid and
# rss in KiB on both), no /proc.

# rss_tree PID — "<total KiB> <pid>..." of PID and every descendant
# (just "0" once PID is gone).
rss_tree() {
    ps -A -o pid= -o ppid= -o rss= 2>/dev/null | awk -v root="$1" '
        { parent[$1] = $2; rss[$1] = $3 }
        END {
            total = 0; pids = ""
            for (p in parent) {
                q = p; hops = 0
                while (q != root && (q in parent) && q > 1 && hops < 64) { q = parent[q]; hops++ }
                if (q == root) { total += rss[p]; pids = pids " " p }
            }
            print total pids
        }'
}

# rss_kill PID — SIGKILL PID and every descendant at once (no ordering
# concern under SIGKILL).
rss_kill() {
    # shellcheck disable=SC2046
    set -- $(rss_tree "$1")
    shift
    [ $# -eq 0 ] || kill -9 "$@" 2>/dev/null
    return 0
}

rss_watch() {
    local cap=$1 log=$2 pid sample total peak=0 killed=0 status
    shift 2
    mkdir -p "$(dirname "$log")"
    : >"$log"
    # One subshell holds CMD and its tee: the tree sampled and killed is
    # both, and its status is CMD's.
    ( set -o pipefail; "$@" 2>&1 | tee -a "$log" ) &
    pid=$!
    # A background job of a non-interactive shell ignores SIGINT, and so
    # does everything it execs: without these traps an interrupted caller
    # would leave CMD running on its own.
    trap 'rss_kill "$pid"; trap - INT; kill -INT $$' INT
    trap 'rss_kill "$pid"; trap - TERM; kill -TERM $$' TERM
    while kill -0 "$pid" 2>/dev/null; do
        sample="$(rss_tree "$pid")"
        total="${sample%% *}"
        [ "$total" -gt "$peak" ] && peak=$total
        if [ "$total" -gt "$cap" ]; then
            rss_kill "$pid"
            killed=1
            break
        fi
        sleep 0.5
    done
    wait "$pid"
    status=$?
    trap - INT TERM
    if [ "$killed" = 1 ]; then
        echo "WATCHDOG_KILL cap_kib=$cap" >>"$log"
        status=137
    fi
    echo "peak_rss_kib=$peak" >>"$log"
    echo "exit=$status" >>"$log"
    return "$status"
}
