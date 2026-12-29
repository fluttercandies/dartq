# legs/15-tree-history.sh — the daemon-less start's tree restore from the
# file-system event history (macOS): with no daemon up, `dartq analyze`
# (library cache on) brings the freshness snapshot the last run archived
# up to date by replaying the events since it instead of walking the
# tree, then answers from the library cache or starts the daemon. After
# each kind of change made while no daemon runs — an edit, the same file
# edited several times, files added and deleted, a file and a directory
# renamed, a touch that changes no content, a checkout rewriting most
# files and back — the run restored the tree from the history and reports
# the diagnostic set `dart analyze` reports; an unchanged tree and the
# touch answer from the cache without a daemon.
#
# Needs macOS and the real Dart SDK (DARTQ_DART_SDK); otherwise SKIP.

# The (severity, code, file, line, column, message) set of one
# `--format json` stdout, deduplicated, one row per line.
history_rows() {
  python3 - "$1" <<'PYEOF'
import json, sys
text = open(sys.argv[1]).read()
start = text.find("{")
doc = json.loads(text[start:]) if start >= 0 else {"diagnostics": []}
rows = set()
for d in doc.get("diagnostics", []):
    loc = d["location"]
    start = loc["range"]["start"]
    rows.add((d["severity"], d["code"], loc["file"], start["line"], start["column"], d["problemMessage"]))
for row in sorted(rows):
    print("|".join(map(str, row)))
PYEOF
}

# history_stop — kills the resident daemons and waits until they are gone.
history_stop() {
  local state pid
  for state in "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/state.json; do
    [ -f "$state" ] || continue
    pid="$(cat "$state")"
    kill "$pid" 2>/dev/null
    for _ in $(seq 100); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.1
    done
  done
}

# history_events — every events-log line of the daemons' directories.
history_events() {
  cat "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/events.log 2>/dev/null
}

# history_has PATTERN — whether any events-log line matches (read whole:
# an early `grep -q` exit fails the pipe under pipefail).
history_has() {
  [ "$(history_events | grep -c -- "$1")" -gt 0 ]
}

# history_clear — empties the events logs: a run's lines are then the
# only ones (a log also restarts on its own past 64 KiB).
history_clear() {
  local log
  for log in "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/events.log; do
    [ -f "$log" ] && : >"$log"
  done
}

# history_wait_saved COUNT — until more than COUNT library-cache save
# verdicts are logged (the entries are written after the reply).
history_wait_saved() {
  for _ in $(seq 600); do
    [ "$(history_events | grep -c 'library cache \(saved\|not saved\)')" -gt "$1" ] && return 0
    sleep 0.5
  done
  return 1
}

# history_check ID DESCRIPTION — one daemon-less run over the tree as it
# stands (over HISTORY_AIM, default `.`): restored from the history (walked
# by the daemon under HISTORY_FIRST, a tree never asked before), the
# oracle's rows.
history_check() {
  local id="$1" what="$2"
  history_stop
  history_clear
  run_dartq_in "r15-$id" "$HISTORY_PKG" analyze --format json "${HISTORY_AIM:-.}" >/dev/null
  local rc=$DQ_RC
  ( cd "$HISTORY_PKG" && "$DARTQ_DART_SDK/bin/dart" analyze --format=json "${HISTORY_AIM:-.}" ) \
    >"$EVIDENCE/r15-$id-oracle.out" 2>/dev/null
  local oracle_rc=$?
  if [ -n "${HISTORY_FIRST:-}" ]; then
    # A tree never asked before has no history: its daemon walks it.
    if history_has 'tree walked (no archive' && ! history_has 'tree restored'; then
      ok "$what: the daemon walked the tree"
    else
      bad "$what: the daemon walked the tree" "$(history_events | grep 'tree ' | tail -2)"
    fi
  elif history_has 'tree restored from its event history'; then
    ok "$what: the tree was restored from the event history"
  else
    bad "$what: the tree was restored from the event history" \
      "$(history_events | grep 'tree ' | tail -1)"
  fi
  assert_eq "$rc" "$oracle_rc" "$what: the exit tier matches dart analyze"
  if [ "$(history_rows "$EVIDENCE/r15-$id.out")" = "$(history_rows "$EVIDENCE/r15-$id-oracle.out")" ]; then
    ok "$what: the rows match dart analyze"
  else
    bad "$what: the rows match dart analyze" \
      "$(diff <(history_rows "$EVIDENCE/r15-$id.out") <(history_rows "$EVIDENCE/r15-$id-oracle.out") | head -5)"
  fi
  # A miss started the daemon: let its entries land before the next run.
  if history_has 'analyzer pid .* started'; then
    history_wait_saved 0 || true
  fi
}

# history_hit ID DESCRIPTION — the last run answered from the cache, no
# daemon started.
history_hit() {
  if history_has 'library cache hit' \
    && ! history_has 'analyzer pid .* started'; then
    ok "$2: answered from the library cache"
  else
    bad "$2: answered from the library cache" "$(history_events | grep 'library cache' | tail -1)"
  fi
  if ls "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/state.json >/dev/null 2>&1 \
    && kill -0 "$(cat "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/state.json | head -1)" 2>/dev/null; then
    bad "$2: no daemon started" "a daemon is up"
  else
    ok "$2: no daemon started"
  fi
}

legs_15_run() {
  leg_begin tree-history "a daemon-less start restores its tree from the event history"
  if [ "$(uname -s)" != Darwin ]; then
    skip "the event history is macOS-only"
    return
  fi
  if [ ! -x "$DARTQ_DART_SDK/bin/dart" ]; then
    skip "no Dart SDK at $DARTQ_DART_SDK"
    return
  fi
  HISTORY_PKG="$E2E_WORK/history/app"
  make_pkg "$HISTORY_PKG" app 3.5
  for i in $(seq 0 59); do
    wf "$HISTORY_PKG/lib/src/f$i.dart" "int f$i() => $i;
"
  done
  wf "$HISTORY_PKG/lib/app.dart" "import 'src/f0.dart';
import 'src/f1.dart';
int app() => f0() + f1() + missing;
"
  wf "$HISTORY_PKG/lib/dir/inner.dart" "int inner() => 0;
"
  git -C "$HISTORY_PKG" init -q
  git -C "$HISTORY_PKG" -c user.email=e2e@dartq -c user.name=e2e add -A
  git -C "$HISTORY_PKG" -c user.email=e2e@dartq -c user.name=e2e commit -qm base
  export DARTQ_LIBRARY_CACHE=1 DARTQ_ANSWER_RECORD=0 DARTQ_DART="$DARTQ_DART_SDK/bin/dart"

  # The first run walks, starts the daemon and archives the tree — its
  # own daemon: an earlier leg's pooled daemon would take the ask in.
  history_stop
  history_clear
  # No pack of the served shape: earlier legs' single-package roots
  # file theirs under the same shape, so this leg's first run drops them.
  rm -rf "$XDG_CACHE_HOME"/dartq/analyzer/libraries/packs
  run_dartq_in r15-seed "$HISTORY_PKG" analyze --format json . >/dev/null
  history_wait_saved 0 || bad "the first run's entries are saved" \
    "$(history_events | grep -E 'library cache|gate' | tail -2)"
  # No pack to look up and no record: the client leaves the walk to the
  # daemon, which takes its capture past the analysis — the entries above
  # came from it.
  if ! history_has 'load skipped' \
    && history_has 'no pack; walk [0-9]* ms, load past the analysis'; then
    ok "the first run's capture loads past the analysis"
  else
    bad "the first run's capture loads past the analysis" \
      "$(history_events | grep 'library cache' | head -3)"
  fi

  history_check same "an unchanged tree"
  history_hit same "an unchanged tree"

  # A pack of the shape, but no facts table of the tree (as for a
  # folder never asked before beside others filed under the same
  # single-root shape): no entry can be keyed there, so the client leaves
  # the walk to the daemon, which takes the load past the analysis.
  rm -f "$XDG_CACHE_HOME"/dartq/analyzer/libraries/facts/*
  history_check nofacts "a tree with no facts table"
  if ! history_has 'load skipped' \
    && history_has 'no facts of the tree; walk [0-9]* ms, load past the analysis'; then
    ok "a tree with no facts table: the client skips the load"
  else
    bad "a tree with no facts table: the client skips the load" \
      "$(history_events | grep 'library cache' | head -3)"
  fi

  # The table gone but the memo kept (`cache gc` evicts the older file
  # first, and a derived load rewrites only the memo): the client
  # derives from the memo and hits, every time.
  rm -f "$XDG_CACHE_HOME"/dartq/analyzer/libraries/facts/*.bin
  history_check memo "a tree with a memo and no table"
  history_hit memo "a tree with a memo and no table"
  history_check memo-again "a tree with a memo and no table, again"
  history_hit memo-again "a tree with a memo and no table, again"

  wf "$HISTORY_PKG/lib/src/f1.dart" "int f1() => 10;
"
  history_check edit "an edit"

  for n in 1 2 3; do
    wf "$HISTORY_PKG/lib/src/f2.dart" "int f2() => 2$n;
"
  done
  wf "$HISTORY_PKG/lib/src/f2.dart" "String f2() => 'last';
"
  history_check edits "the same file edited several times"

  wf "$HISTORY_PKG/lib/src/added.dart" "int added() => undefinedName;
"
  rm "$HISTORY_PKG/lib/src/f3.dart"
  history_check add-delete "a file added and another deleted"

  mv "$HISTORY_PKG/lib/src/f4.dart" "$HISTORY_PKG/lib/src/f4_renamed.dart"
  history_check rename "a file renamed"

  mv "$HISTORY_PKG/lib/dir" "$HISTORY_PKG/lib/dir_renamed"
  history_check dir-rename "a directory renamed"

  touch "$HISTORY_PKG/lib/src/f5.dart"
  history_check touch "a touch that changes no content"
  history_hit touch "a touch that changes no content"

  git -C "$HISTORY_PKG" add -A
  git -C "$HISTORY_PKG" -c user.email=e2e@dartq -c user.name=e2e commit -qm edits
  git -C "$HISTORY_PKG" checkout -q -b rewrite
  for i in $(seq 6 59); do
    wf "$HISTORY_PKG/lib/src/f$i.dart" "int f$i() => -$i + broken;
"
  done
  git -C "$HISTORY_PKG" -c user.email=e2e@dartq -c user.name=e2e commit -qam rewrite
  git -C "$HISTORY_PKG" checkout -q master 2>/dev/null || git -C "$HISTORY_PKG" checkout -q main
  history_check checkout-back "a checkout back over a rewrite of most files"
  git -C "$HISTORY_PKG" checkout -q rewrite
  history_check checkout "a checkout rewriting most files"

  # A file aim outside any repository: the cache's base is the file's
  # folder, so a row in the file itself is cached like any other.
  HISTORY_PKG="$E2E_WORK/history/plain"
  make_pkg "$HISTORY_PKG" plain 3.5
  wf "$HISTORY_PKG/lib/a.dart" "void a() { int x = 1; }
"
  HISTORY_AIM=lib/a.dart
  HISTORY_FIRST=1 history_check plain-file "a file aim outside a repository"
  history_check plain-file-again "a file aim outside a repository, again"
  history_hit plain-file-again "a file aim outside a repository, again"
  unset HISTORY_AIM
  history_stop
  for log in "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/events.log; do
    echo "== $log"; cat "$log"; cat "$(dirname "$log")/spec.json"; echo
  done > "$EVIDENCE/r15-events.log"
  ls -la "$XDG_CACHE_HOME"/dartq/analyzer/caches/* >> "$EVIDENCE/r15-events.log" 2>&1
  unset DARTQ_LIBRARY_CACHE DARTQ_ANSWER_RECORD DARTQ_DART
}
