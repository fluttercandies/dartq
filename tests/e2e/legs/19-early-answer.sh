# legs/19-early-answer.sh — a live resident daemon answers an edit back
# to a state it already analyzed from the library cache, ahead of the
# server's settle: a file switched between two states (and a hard-linked
# file switched through its name outside the tree) answers each switch
# with the rows `dart analyze` reports, the events log names the early
# answer, and the settled answer the daemon renders after it matched it.
# Each switch asks with the server stopped until the client returned, so
# the early answer never races the settle.
# Two clients asking at once after a switch both get the oracle's rows.
# An entry injected into the library cache that answers early is
# contradicted by the settle: reported as a bug, dropped, never again.
# A settle that fails after an early answer (its server stopped, then
# killed) leaves the client that answer alone; the next ask is right.
#
# Needs a Unix host and the real Dart SDK (DARTQ_DART_SDK); otherwise
# SKIP.

# early_check ID DESCRIPTION — one run against the oracle, answered by
# the daemon the last run left up, once that run's entries are written.
early_check() {
  local id="$1" what="$2"
  history_clear
  run_dartq_in "r19-$id" "$EARLY_APP" analyze --format json . >/dev/null
  early_judge "$id" "$what"
}

# early_switch ID DESCRIPTION FILE CONTENT — writes CONTENT to FILE and
# asks with the analysis server stopped, so the settle cannot return
# before the library cache lookup (a loaded host otherwise lets a running
# server settle first, and that ask has no early answer to check). The
# server continues once the client returned; a client the cache never
# answers gets the settle once the watchdog continues the server.
early_switch() {
  local id="$1" what="$2" file="$3" content="$4"
  history_clear
  kill -STOP "$EARLY_SERVER"
  ( sleep 30; kill -CONT "$EARLY_SERVER" 2>/dev/null ) &
  local watchdog=$!
  wf "$file" "$content"
  run_dartq_in "r19-$id" "$EARLY_APP" analyze --format json . >/dev/null
  kill -CONT "$EARLY_SERVER"
  kill "$watchdog" 2>/dev/null
  wait "$watchdog" 2>/dev/null
  early_judge "$id" "$what"
}

# early_judge ID DESCRIPTION — the run's exit tier and rows against the
# oracle's, once its entries are written: the oracle runs after the
# daemon's settle, never beside it.
early_judge() {
  local id="$1" what="$2" rc=$DQ_RC
  early_settled
  local started
  started="$(history_events | sed -n 's/.*analyzer pid \([0-9][0-9]*\) started.*/\1/p' | tail -1)"
  [ -n "$started" ] && EARLY_SERVER=$started
  early_oracle "$id"
  assert_eq "$rc" "$(cat "$EVIDENCE/r19-$id-oracle.rc")" "$what: the exit tier matches dart analyze"
  early_rows "$id" "$what"
}

# early_oracle ID — `dart analyze` over the tree as it stands.
early_oracle() {
  local rc=0
  ( cd "$EARLY_APP" && "$DARTQ_DART_SDK/bin/dart" analyze --format=json . ) \
    >"$EVIDENCE/r19-$1-oracle.out" 2>/dev/null || rc=$?
  echo "$rc" >"$EVIDENCE/r19-$1-oracle.rc"
}

# early_rows ID DESCRIPTION — run ID's rows are the oracle's.
early_rows() {
  if [ "$(history_rows "$EVIDENCE/r19-$1.out")" = "$(history_rows "$EVIDENCE/r19-$1-oracle.out")" ]; then
    ok "$2: the rows match dart analyze"
  else
    bad "$2: the rows match dart analyze" \
      "$(diff <(history_rows "$EVIDENCE/r19-$1.out") <(history_rows "$EVIDENCE/r19-$1-oracle.out") | head -5)"
  fi
}

# early_settled — until the last ask's library entries are written (or
# refused): they are written after the settle, past the reply.
early_settled() {
  for _ in $(seq 600); do
    [ "$(history_events | grep -c 'library cache \(saved\|not saved\)')" -gt 0 ] && return 0
    sleep 0.2
  done
  return 1
}

# early_answered DESCRIPTION — the last run was answered ahead of the
# settle, and the settled answer matched.
early_answered() {
  if history_has 'ahead of the settle (.*the settled answer matched)'; then
    ok "$1: answered from the library cache ahead of the settle"
  else
    bad "$1: answered from the library cache ahead of the settle" \
      "$(history_events | grep -v '^$' | tail -3)"
  fi
}

# early_never_differed — no early answer of the leg differed from its
# settled answer.
early_never_differed() {
  if grep -q 'the settled answer differed\|the settle did not answer' "$EVIDENCE"/r19-events.log 2>/dev/null; then
    bad "no early answer differed from its settle" "$(grep 'ahead of the settle' "$EVIDENCE"/r19-events.log | tail -3)"
  else
    ok "no early answer differed from its settle"
  fi
}

legs_19_run() {
  leg_begin early-answer "a live daemon answers a state it analyzed before ahead of the settle"
  if [ ! -x "$DARTQ_DART_SDK/bin/dart" ]; then
    skip "no Dart SDK at $DARTQ_DART_SDK"
    return
  fi
  local work="$E2E_WORK/early"
  rm -rf "$work"
  EARLY_APP="$work/repo/app"
  make_pkg "$EARLY_APP" app
  wf "$EARLY_APP/lib/a.dart" "int a() => 1;
"
  wf "$EARLY_APP/lib/b.dart" "import 'a.dart';
int b() => a() + 1;
"
  wf "$EARLY_APP/lib/h.dart" "int h = 1;
"
  mkdir -p "$work/outside"
  ln "$EARLY_APP/lib/h.dart" "$work/outside/h.dart"
  git -C "$work/repo" init -q
  export DARTQ_DART="$DARTQ_DART_SDK/bin/dart" DARTQ_IDE=0 DARTQ_LIBRARY_CACHE=1 DARTQ_ANSWER_RECORD=0
  history_stop
  : >"$EVIDENCE/r19-events.log"

  local state_a="int a() => 1;
"
  local state_b="String a() => 1;
"
  early_check seed "the first run"
  wf "$EARLY_APP/lib/a.dart" "$state_b"
  early_check b-first "a first edit to a new state"
  history_events >>"$EVIDENCE/r19-events.log"
  local round
  for round in 1 2 3; do
    early_switch "a-$round" "back to the first state ($round)" "$EARLY_APP/lib/a.dart" "$state_a"
    history_events >>"$EVIDENCE/r19-events.log"
    early_answered "back to the first state ($round)"
    early_switch "b-$round" "back to the edited state ($round)" "$EARLY_APP/lib/a.dart" "$state_b"
    history_events >>"$EVIDENCE/r19-events.log"
    early_answered "back to the edited state ($round)"
  done

  # The hard-linked file, written through its name outside the tree.
  wf "$work/outside/h.dart" "int h = 'bad';
"
  early_check h-bad "a hard-linked file written outside the tree"
  history_events >>"$EVIDENCE/r19-events.log"
  wf "$work/outside/h.dart" "int h = 1;
"
  early_check h-back "the hard-linked file back"
  history_events >>"$EVIDENCE/r19-events.log"
  wf "$work/outside/h.dart" "int h = 'bad';
"
  early_check h-bad-again "the hard-linked file written outside the tree again"
  history_events >>"$EVIDENCE/r19-events.log"

  # An inconsistent entry, injected into the pack: the early answer it
  # gives is contradicted by the settle, which the events log reports as
  # a bug, the entries of that tree are dropped, and the next switch to
  # that state answers dart analyze's rows again — never the injected one.
  wf "$EARLY_APP/lib/a.dart" "$state_a"
  early_check inj-a "the first state before the injection"
  local pack injected=0
  for pack in "$XDG_CACHE_HOME"/dartq/analyzer/libraries/packs/*.json; do
    [ -f "$pack" ] || continue
    grep -q "can't be returned" "$pack" || continue
    perl -pi -e "s/can't be returned/is an injected row/g" "$pack"
    injected=1
  done
  assert_eq "$injected" 1 "the edited state's entry is in a pack to inject into"
  kill -STOP "$EARLY_SERVER"
  ( sleep 30; kill -CONT "$EARLY_SERVER" 2>/dev/null ) &
  local watchdog=$!
  wf "$EARLY_APP/lib/a.dart" "$state_b"
  history_clear
  run_dartq_in r19-inj-b "$EARLY_APP" analyze --format json . >/dev/null
  kill -CONT "$EARLY_SERVER"
  kill "$watchdog" 2>/dev/null
  wait "$watchdog" 2>/dev/null
  early_settled
  history_events >"$EVIDENCE/r19-inj-events.log"
  assert_contains "$(cat "$EVIDENCE/r19-inj-b.out")" "is an injected row" \
    "the injected entry answered ahead of the settle"
  if grep -q 'BUG: the early answer differed from the settled one (.*is an injected row' "$EVIDENCE/r19-inj-events.log" &&
    grep -q 'library cache dropped [1-9][0-9]* entries of the contradicted tree' "$EVIDENCE/r19-inj-events.log"; then
    ok "the contradicted early answer is reported as a bug and its entries dropped"
  else
    bad "the contradicted early answer is reported as a bug and its entries dropped" \
      "$(grep -E 'BUG|dropped|ahead of the settle' "$EVIDENCE/r19-inj-events.log" | tail -3)"
  fi
  wf "$EARLY_APP/lib/a.dart" "$state_a"
  early_check inj-a2 "the first state after the injection"
  early_switch inj-b2 "the edited state after the injection" "$EARLY_APP/lib/a.dart" "$state_b"
  early_answered "the edited state after the injection"
  if grep -q "is an injected row" "$EVIDENCE/r19-inj-b2.out"; then
    bad "the injected row never answers again" "$(head -c 300 "$EVIDENCE/r19-inj-b2.out")"
  else
    ok "the injected row never answers again"
  fi
  history_clear
  run_dartq_in r19-inj-stats "$EARLY_APP" analyze --stats --format json . >/dev/null
  assert_contains "$(err_of r19-inj-stats)" "1 early answers of this daemon differed from their settle" \
    "--stats reports the contradicted early answer"

  # The settle failing after an early answer: the analysis server is
  # stopped before a switch, so the early answer is the only one that can
  # reach the client; killed once the client returned, it fails the
  # settle and the daemon restarts it. The client got that one answer,
  # dart analyze's, and the next ask is answered right by the new server.
  # A state no cache holds: the run starts a fresh daemon.
  history_stop
  wf "$EARLY_APP/lib/a.dart" "int a() => 2;
"
  early_check fail-seed "a fresh daemon before a failing settle"
  local server_pid
  server_pid="$(history_events | sed -n 's/.*analyzer pid \([0-9][0-9]*\) started.*/\1/p' | tail -1)"
  if [ -n "$server_pid" ] && kill -STOP "$server_pid" 2>/dev/null; then
    # A watchdog: a client the early answer never reached must not hang
    # the suite.
    ( sleep 60; kill -KILL "$server_pid" 2>/dev/null ) &
    local watchdog=$!
    wf "$EARLY_APP/lib/a.dart" "$state_b"
    history_clear
    run_dartq_in r19-fail-b "$EARLY_APP" analyze --format json . >/dev/null
    local rc=$DQ_RC
    kill -KILL "$server_pid" 2>/dev/null
    kill "$watchdog" 2>/dev/null
    wait "$watchdog" 2>/dev/null
    early_oracle fail-b
    assert_eq "$rc" "$(cat "$EVIDENCE/r19-fail-b-oracle.rc")" "a failing settle: the exit tier matches dart analyze"
    early_rows fail-b "a failing settle"
    if python3 -c 'import json, sys; json.loads(open(sys.argv[1]).read())' "$EVIDENCE/r19-fail-b.out" 2>/dev/null; then
      ok "a failing settle: the client got the early answer alone"
    else
      bad "a failing settle: the client got the early answer alone" "$(head -c 300 "$EVIDENCE/r19-fail-b.out")"
    fi
    local restarted=0
    for _ in $(seq 300); do
      if history_has 'analyzer pid .* started (fault)' && history_has 'ahead of the settle'; then
        restarted=1
        break
      fi
      sleep 0.2
    done
    if [ "$restarted" = 1 ] && history_has 'answered from the library cache ahead of the settle'; then
      ok "a failing settle: answered ahead of it, the server restarted"
    else
      bad "a failing settle: answered ahead of it, the server restarted" "$(history_events | tail -4)"
    fi
    early_settled
    history_events >"$EVIDENCE/r19-fail-events.log"
    wf "$EARLY_APP/lib/a.dart" "$state_a"
    early_check fail-a "the next ask after a failing settle"
    if history_has 'analyzer pid .* started'; then
      bad "the next ask after a failing settle rides the restarted server" "$(history_events | grep started | tail -1)"
    else
      ok "the next ask after a failing settle rides the restarted server"
    fi
  else
    bad "a failing settle: the server to stop" "no live analyzer pid in the events log"
  fi

  # Two clients at once after a switch.
  wf "$EARLY_APP/lib/a.dart" "$state_a"
  history_clear
  ( cd "$EARLY_APP" && "$DARTQ" analyze --format json . ) >"$EVIDENCE/r19-pair-1.out" 2>"$EVIDENCE/r19-pair-1.err" &
  local first=$!
  ( cd "$EARLY_APP" && "$DARTQ" analyze --format json . ) >"$EVIDENCE/r19-pair-2.out" 2>"$EVIDENCE/r19-pair-2.err" &
  local second=$!
  wait "$first"
  wait "$second"
  early_oracle pair-1
  cp "$EVIDENCE/r19-pair-1-oracle.out" "$EVIDENCE/r19-pair-2-oracle.out"
  early_rows pair-1 "the first of two clients at once"
  early_rows pair-2 "the second of two clients at once"
  early_settled
  history_events >>"$EVIDENCE/r19-events.log"
  early_never_differed

  history_stop
  unset DARTQ_DART DARTQ_IDE DARTQ_LIBRARY_CACHE DARTQ_ANSWER_RECORD
}
