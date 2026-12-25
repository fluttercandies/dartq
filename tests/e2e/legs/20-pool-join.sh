# legs/20-pool-join.sh — a pooled daemon joining a root keeps every edit
# the server was not handed yet: an edit followed by a run over a nested
# root (`analyze lib`, `analyze lib/b.dart`) or a sibling worktree joins
# that root, and every run — over the package, the nested root, one file,
# either worktree — prints the bytes and exits with the tier of
# `dart analyze --format=json` over the same aims and the tree as it
# stands. No early answer differs from its
# settle, and no library cache entry the daemon writes answers a state
# with another state's rows.
#
# Needs a Unix host and the real Dart SDK (DARTQ_DART_SDK); otherwise
# SKIP.

# join_check ID DIR DESCRIPTION AIM... — one run of AIMs in DIR against
# `dart analyze` over the same aims.
join_check() {
  local id="$1" dir="$2" what="$3"
  shift 3
  run_dartq_in "r20-$id" "$dir" analyze --format json "$@" >/dev/null
  local rc=$DQ_RC oracle_rc=0
  ( cd "$dir" && "$DARTQ_DART_SDK/bin/dart" analyze --format=json "$@" ) \
    >"$EVIDENCE/r20-$id-oracle.out" 2>/dev/null || oracle_rc=$?
  assert_eq "$rc" "$oracle_rc" "$what: the exit tier matches dart analyze"
  if cmp -s "$EVIDENCE/r20-$id.out" "$EVIDENCE/r20-$id-oracle.out"; then
    ok "$what: the output is dart analyze's, byte for byte"
  else
    bad "$what: the output is dart analyze's, byte for byte" \
      "$(diff <(history_rows "$EVIDENCE/r20-$id.out") <(history_rows "$EVIDENCE/r20-$id-oracle.out") | head -5)"
  fi
  # The entries are written past the reply: the next run's edit lands
  # after them, as a user's would.
  sleep 2
}

legs_20_run() {
  leg_begin pool-join "a pooled daemon joining a root keeps the edits its server was not handed"
  if [ ! -x "$DARTQ_DART_SDK/bin/dart" ]; then
    skip "no Dart SDK at $DARTQ_DART_SDK"
    return
  fi
  local work="$E2E_WORK/pool-join"
  rm -rf "$work"
  local app="$work/repo/app"
  make_pkg "$app" app
  wf "$app/lib/b.dart" "import 'a.dart';
int b() => a() + 1;
"
  # Two states of a.dart: a warning (exit tier 2), and errors in a.dart
  # and in b.dart, which imports it (tier 3).
  local warned="int a() => 1;
int _unused() => 0;
"
  local broken="String a() => 1;
"
  wf "$app/lib/a.dart" "$broken"
  git -C "$work/repo" init -q
  git -C "$work/repo" add -A
  git -C "$work/repo" -c user.name=e2e -c user.email=e2e@example.invalid commit -qm seed
  export DARTQ_DART="$DARTQ_DART_SDK/bin/dart" DARTQ_IDE=0 DARTQ_LIBRARY_CACHE=1 DARTQ_ANSWER_RECORD=0
  history_stop
  history_clear

  # The report's reproduction: the package served, an edit, then a run
  # over the nested root before the package again.
  join_check seed "$app" "the first run" .
  join_check seed-again "$app" "the second run" .
  wf "$app/lib/a.dart" "$warned"
  join_check nested-lib "$app" "an edit, then a run over lib" lib
  join_check nested-pkg "$app" "the package after the nested run" .
  join_check nested-file "$app" "one file after the nested run" lib/b.dart

  # Edits alternating with the package, the nested root and one file.
  local round
  for round in 1 2; do
    wf "$app/lib/a.dart" "$broken"
    join_check "file-$round" "$app" "an edit, then one file ($round)" lib/b.dart
    wf "$app/lib/a.dart" "$warned"
    join_check "pkg-$round" "$app" "an edit, then the package ($round)" .
    wf "$app/lib/a.dart" "$broken"
    join_check "lib-$round" "$app" "an edit, then lib ($round)" lib
    wf "$app/lib/a.dart" "$warned"
    join_check "lib-file-$round" "$app" "an edit, then one file of lib ($round)" lib/a.dart
  done

  # A sibling worktree joins the pool while an edit to the first one is
  # pending, then nested roots of both.
  local peer="$work/peer"
  git -C "$work/repo" worktree add -q "$peer" >/dev/null 2>&1
  make_pkg "$peer/app" app
  wf "$app/lib/a.dart" "$broken"
  join_check peer-join "$peer/app" "a sibling worktree joining with an edit pending" .
  join_check peer-first "$app" "the first worktree after the join" .
  wf "$app/lib/a.dart" "$warned"
  wf "$peer/app/lib/a.dart" "$warned"
  join_check peer-lib "$peer/app" "edits to both, then the sibling's lib" lib
  join_check peer-first-lib "$app" "the first worktree's lib" lib
  wf "$peer/app/lib/a.dart" "$broken"
  join_check peer-file "$app" "an edit to the sibling, then a file of the first" lib/b.dart
  join_check peer-back "$peer/app" "the sibling after it" .
  if history_has 'BUG'; then
    bad "no early answer differed and no diff went missing" "$(history_events | grep BUG | tail -3)"
  else
    ok "no early answer differed and no diff went missing"
  fi
  history_events >"$EVIDENCE/r20-events.log"
  history_stop
  unset DARTQ_DART DARTQ_IDE DARTQ_LIBRARY_CACHE DARTQ_ANSWER_RECORD
}
