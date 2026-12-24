#!/usr/bin/env bash
# rss-watch-test.sh — checks scripts/lib/rss-watch.sh on this machine: a
# process the watched command detaches (its own process group, reparented
# to PID 1) is counted, killed at the cap, and stopped when the command
# ends; a process given the leader's pid again is not taken for it. Exit 0
# when every check holds.
set -u -o pipefail
cd "$(dirname "$0")/../.." || exit 2
. scripts/lib/rss-watch.sh

work="$(mktemp -d "${TMPDIR:-/tmp}/rss-watch-test.XXXXXX")"
trap 'rm -rf "$work"' EXIT
fails=0
check() {
    if eval "$2"; then
        echo "ok   $1"
    else
        echo "FAIL $1"
        fails=$((fails + 1))
    fi
}

# A detached child that holds ~200 MiB until killed, its pid written to
# the file named, its output away from the command's (as a daemon's is);
# its starter exits at once.
hog="$work/hog.py"
cat >"$hog" <<'EOF'
import os, sys, time
if os.fork():
    sys.exit(0)
os.setpgid(0, 0)
null = os.open(os.devnull, os.O_RDWR)
for fd in (0, 1, 2):
    os.dup2(null, fd)
block = bytearray(200 * 1024 * 1024)
for i in range(0, len(block), 4096):
    block[i] = 1
open(sys.argv[1], "w").write(str(os.getpid()))
time.sleep(60)
EOF

alive() { kill -0 "$(cat "$1" 2>/dev/null || echo 0)" 2>/dev/null; }

# Counted and stopped at the end: the command outlives the hog's start by
# a few samples, then exits 3.
rss_watch 4194304 "$work/left.log" bash -c "python3 '$hog' '$work/left.pid'; sleep 2; exit 3" >/dev/null
status=$?
check "the command's status is returned" '[ "$status" = 3 ]'
peak="$(sed -n 's/^peak_rss_kib=//p' "$work/left.log")"
check "the detached child counts toward the peak ($peak KiB)" '[ "${peak:-0}" -gt 150000 ]'
check "the detached child is stopped when the command ends" '! alive "$work/left.pid"'
check "the log says so" 'grep -q "^leftovers_stopped=1$" "$work/left.log"'

# Killed at the cap, with the command still running.
rss_watch 102400 "$work/cap.log" bash -c "python3 '$hog' '$work/cap.pid'; sleep 30" >/dev/null
status=$?
check "a tree over the cap is killed (137)" '[ "$status" = 137 ]'
check "the log records the kill" 'grep -q "^WATCHDOG_KILL cap_kib=102400$" "$work/cap.log"'
sleep 0.5
check "the detached child is killed with it" '! alive "$work/cap.pid"'

# Another process under the leader's pid (a pid handed out again once the
# leader exited) is not taken for it: neither it, nor what descends from
# it, nor the session it leads counts, while the leader itself does.
bash -c 'sleep 30 & wait' &
stranger=$!
python3 -c 'import os, time; os.setsid(); time.sleep(30)' &
leader=$!
sleep 0.5
tree() { set -- $(rss_tree "$@"); shift; echo "$#"; }
check "the leader and its child count" '[ "$(tree "$stranger" "$(rss_ident "$stranger")")" = 2 ]'
check "another process under its pid counts for nothing" '[ "$(tree "$stranger" "1 Thu Jan  1 00:00:00 1970")" = 0 ]'
check "a session another process leads under its pid counts for nothing" \
    '[ "$(tree "$leader" "1 Thu Jan  1 00:00:00 1970")" = 0 ]'
check "the session its leader leads counts" '[ "$(tree "$leader" "$(rss_ident "$leader")")" = 1 ]'
pkill -P "$stranger" 2>/dev/null
kill "$stranger" "$leader" 2>/dev/null
wait 2>/dev/null

[ "$fails" = 0 ]
