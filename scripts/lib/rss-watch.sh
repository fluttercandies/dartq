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
# CMD's leader is told by its pid, parent pid and start time, taken when it
# starts: once it has exited, a process given its pid again (whose parent
# or start differs) is not taken for it, so neither it nor what descends
# from it is counted or killed. A session id is not handed out again while
# a member of the session lives, so the leftovers stay told by it.
#
# Portable over macOS and Linux: one `ps -A` per sample (pid, ppid and rss
# in KiB on both), no /proc; python3 makes the session (setsid, getsid,
# which macOS's ps does not show). Without python3 the watch falls back to
# CMD's descendants by parent pid, and says so in LOG.

# The session helper: `setsid CMD...` execs CMD as a session leader;
# `members ROOT IDENT` prints "<total KiB> <pid>..." of ROOT's session and
# of every descendant of ROOT while ROOT is the process IDENT names (just
# "0" once all are gone).
RSS_WATCH_PY='
import os, subprocess, sys
if sys.argv[1] == "setsid":
    os.setsid()
    os.execvp(sys.argv[2], sys.argv[2:])
root, ident = int(sys.argv[2]), sys.argv[3]
parent, rss, born = {}, {}, {}
listing = subprocess.run(["ps", "-A", "-o", "pid=", "-o", "ppid=", "-o", "rss=", "-o", "lstart="],
                         capture_output=True, text=True).stdout
for row in listing.splitlines():
    fields = row.split()
    if len(fields) > 3:
        pid, ppid, kib = map(int, fields[:3])
        parent[pid], rss[pid] = ppid, kib
        born[pid] = " ".join(fields[1:2] + fields[3:])
# The leader, or no process: another one under its pid is not it, and
# one leading a session of its own there means the session is gone.
leader = root in parent and born[root] == ident
if root in parent and not leader:
    try:
        if os.getsid(root) == root:
            print("0")
            sys.exit(0)
    except OSError:
        pass
def member(pid):
    if pid == root and not leader:
        return False
    try:
        if os.getsid(pid) == root:
            return True
    except OSError:
        pass
    hops = 0
    while leader and pid != root and pid in parent and pid > 1 and hops < 64:
        pid, hops = parent[pid], hops + 1
    return leader and pid == root
members = [pid for pid in parent if member(pid)]
print(" ".join(map(str, [sum(rss[pid] for pid in members)] + members)))
'

rss_has_python() {
    command -v python3 >/dev/null 2>&1
}

# rss_ident PID — PID's parent pid and start time ("<ppid> <lstart>"),
# the identity rss_tree checks the leader against; empty once it is gone.
rss_ident() {
    ps -o ppid= -o lstart= -p "$1" 2>/dev/null | awk '{ $1 = $1; print }'
}

# rss_tree PID IDENT — "<total KiB> <pid>..." of PID's session and every
# descendant of PID while PID is the process IDENT names (just "0" once
# all are gone).
rss_tree() {
    if rss_has_python; then
        python3 -c "$RSS_WATCH_PY" members "$1" "$2"
        return
    fi
    ps -A -o pid= -o ppid= -o rss= -o lstart= 2>/dev/null | awk -v root="$1" -v ident="$2" '
        {
            parent[$1] = $2; rss[$1] = $3
            born = $2; for (i = 4; i <= NF; i++) born = born " " $i
            if ($1 == root) leader = (born == ident)
        }
        END {
            total = 0; pids = ""
            if (leader) for (p in parent) {
                q = p; hops = 0
                while (q != root && (q in parent) && q > 1 && hops < 64) { q = parent[q]; hops++ }
                if (q == root) { total += rss[p]; pids = pids " " p }
            }
            print total pids
        }'
}

# rss_kill PID IDENT [SIGNAL] — signal (default KILL) every process
# rss_tree lists for PID at once (no ordering concern under SIGKILL).
rss_kill() {
    local signal=${3:-9}
    # shellcheck disable=SC2046
    set -- $(rss_tree "$1" "$2")
    shift
    [ $# -eq 0 ] || kill "-$signal" "$@" 2>/dev/null
    return 0
}

rss_watch() {
    local cap=$1 log=$2 pid ident sample total peak=0 killed=0 status left waited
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
    ident="$(rss_ident "$pid")"
    # A background job of a non-interactive shell ignores SIGINT, and so
    # does everything it execs: without these traps an interrupted caller
    # would leave CMD running on its own.
    trap 'rss_kill "$pid" "$ident"; trap - INT; kill -INT $$' INT
    trap 'rss_kill "$pid" "$ident"; trap - TERM; kill -TERM $$' TERM
    while kill -0 "$pid" 2>/dev/null; do
        sample="$(rss_tree "$pid" "$ident")"
        total="${sample%% *}"
        [ "$total" -gt "$peak" ] && peak=$total
        if [ "$total" -gt "$cap" ]; then
            rss_kill "$pid" "$ident"
            killed=1
            break
        fi
        sleep 0.5
    done
    wait "$pid"
    status=$?
    # What CMD started and left running: counted until stopped.
    sample="$(rss_tree "$pid" "$ident")"
    left=$(( $(echo "$sample" | wc -w) - 1 ))
    if [ "$left" -gt 0 ]; then
        rss_kill "$pid" "$ident" TERM
        waited=0
        while [ "$waited" -lt 4 ]; do
            sample="$(rss_tree "$pid" "$ident")"
            total="${sample%% *}"
            [ "$total" -gt "$peak" ] && peak=$total
            [ "$total" = 0 ] && break
            sleep 0.5
            waited=$((waited + 1))
        done
        rss_kill "$pid" "$ident"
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
