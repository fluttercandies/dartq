# rss-watch.sh — an RSS watchdog for one command's process tree (sourced).
#
# rss_watch CAP_KIB LOG CMD... runs CMD with its output (stderr merged)
# appended to LOG and on stdout, samples the resident memory of CMD and every
# process it started every half second, and kills them all once the sum
# passes CAP_KIB. It returns CMD's exit status, or 137 after a kill, and
# ends LOG with one `peak_rss_kib=N` line and one `exit=N` line (plus
# `WATCHDOG_KILL cap_kib=N` before them after a kill, and
# `leftovers_stopped=N` when processes outlived CMD).
#
# "Every process it started" includes the ones that detach: CMD runs as the
# leader of a session of its own, and a process that leaves the tree (a
# resident daemon in its own process group, reparented to PID 1 once its
# starter exits) stays in that session. Such leftovers are stopped when CMD
# ends (SIGTERM, SIGKILL 2 s later), so nothing CMD started runs unwatched.
# Only a process that starts a session of its own escapes; dartq's do not.
#
# Portable over macOS and Linux: one `ps -A` per sample (pid, ppid and rss
# in KiB on both), no /proc; python3 makes the session (setsid, getsid,
# which macOS's ps does not show). Without python3 the watch falls back to
# CMD's descendants by parent pid, and says so in LOG.

# The session helper: `setsid CMD...` execs CMD as a session leader;
# `members ROOT` prints "<total KiB> <pid>..." of ROOT's session and of
# every descendant of ROOT (just "0" once all are gone).
RSS_WATCH_PY='
import os, subprocess, sys
if sys.argv[1] == "setsid":
    os.setsid()
    os.execvp(sys.argv[2], sys.argv[2:])
root = int(sys.argv[2])
parent, rss = {}, {}
listing = subprocess.run(["ps", "-A", "-o", "pid=", "-o", "ppid=", "-o", "rss="],
                         capture_output=True, text=True).stdout
for row in listing.splitlines():
    fields = row.split()
    if len(fields) == 3:
        pid, ppid, kib = map(int, fields)
        parent[pid], rss[pid] = ppid, kib
def member(pid):
    try:
        if os.getsid(pid) == root:
            return True
    except OSError:
        pass
    hops = 0
    while pid != root and pid in parent and pid > 1 and hops < 64:
        pid, hops = parent[pid], hops + 1
    return pid == root
members = [pid for pid in parent if member(pid)]
print(" ".join(map(str, [sum(rss[pid] for pid in members)] + members)))
'

rss_has_python() {
    command -v python3 >/dev/null 2>&1
}

# rss_tree PID — "<total KiB> <pid>..." of PID's session and every
# descendant (just "0" once all are gone).
rss_tree() {
    if rss_has_python; then
        python3 -c "$RSS_WATCH_PY" members "$1"
        return
    fi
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

# rss_kill PID [SIGNAL] — signal (default KILL) every process rss_tree
# lists for PID at once (no ordering concern under SIGKILL).
rss_kill() {
    local signal=${2:-9}
    # shellcheck disable=SC2046
    set -- $(rss_tree "$1")
    shift
    [ $# -eq 0 ] || kill "-$signal" "$@" 2>/dev/null
    return 0
}

rss_watch() {
    local cap=$1 log=$2 pid sample total peak=0 killed=0 status left waited
    shift 2
    mkdir -p "$(dirname "$log")"
    : >"$log"
    # One subshell holds CMD and its tee: the tree sampled and killed is
    # both, and its status is CMD's. With python3 it leads a new session.
    if rss_has_python; then
        python3 -c "$RSS_WATCH_PY" setsid bash -c \
            'set -o pipefail; log=$1; shift; "$@" 2>&1 | tee -a "$log"' rss-watch "$log" "$@" &
    else
        echo "rss-watch: no python3; watching CMD's descendants only" >>"$log"
        ( set -o pipefail; "$@" 2>&1 | tee -a "$log" ) &
    fi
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
    # What CMD started and left running: counted until stopped.
    sample="$(rss_tree "$pid")"
    left=$(( $(echo "$sample" | wc -w) - 1 ))
    if [ "$left" -gt 0 ]; then
        rss_kill "$pid" TERM
        waited=0
        while [ "$waited" -lt 4 ]; do
            sample="$(rss_tree "$pid")"
            total="${sample%% *}"
            [ "$total" -gt "$peak" ] && peak=$total
            [ "$total" = 0 ] && break
            sleep 0.5
            waited=$((waited + 1))
        done
        rss_kill "$pid"
        echo "leftovers_stopped=$left" >>"$log"
    fi
    trap - INT TERM
    if [ "$killed" = 1 ]; then
        echo "WATCHDOG_KILL cap_kib=$cap" >>"$log"
        status=137
    fi
    echo "peak_rss_kib=$peak" >>"$log"
    echo "exit=$status" >>"$log"
    return "$status"
}
