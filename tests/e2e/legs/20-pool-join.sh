# legs/20-pool-join.sh — a pooled daemon joining a root keeps every edit
# the server was not handed yet: an edit followed by a run over a nested
# root (`analyze lib`, `analyze lib/b.dart`) or a sibling worktree joins
# that root, and every run — over the package, the nested root, one file,
# either worktree — prints the bytes and exits with the tier of
# `dart analyze --format=json` over the same aims and the tree as it
# stands. No early answer differs from its
# settle, and no library cache entry the daemon writes answers a state
# with another state's rows. A root the pool evicted, edited, and joined
# again is analyzed as it stands (`DARTQ_POOL_HOT_SECS`, the test-only
# hot window, lets the roots go cold within seconds). A root that joins
# while the cold arm's first capture is still being written leaves no
# archive of the old tree under the joined set's key: a later daemon over
# both roots sees an edit to the joined one.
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

  # A folder the package's walk skips — dot-named, or below one — is
  # analyzed when named: the pool's server over the package would leave
  # it out (`dart analyze . .hidden` reports nothing under `.hidden`).
  wf "$app/.hidden/h.dart" "void h() { int z = 1; }
"
  wf "$app/lib/.dot/sub/d.dart" "void d() { int q = 1; }
"
  join_check dot-dir "$app" "a dot-named folder after the package" .hidden
  join_check dot-sub "$app" "a folder below a dot-named one" lib/.dot/sub
  join_check dot-pkg "$app" "the package after them" .
  rm -rf "$app/.hidden" "$app/lib/.dot"

  # A glob that matches a folder but no file below it: the walk drops
  # the folder, and an overlay of a file there would have the server
  # analyze it (`isAnalyzed` reads the globs against the file alone).
  # Edits, additions and deletions there leave it out.
  wf "$app/analysis_options.yaml" "analyzer:
  exclude:
    - lib/g2*
"
  wf "$app/lib/g2/x/h.dart" "void h() { int z = 1; }
"
  join_check glob-pkg "$app" "the package beside a globbed folder" .
  wf "$app/lib/g2/x/h.dart" "void h() { int y = 1; }
"
  wf "$app/lib/g2/x/n.dart" "void n() { int x = 1; }
"
  join_check glob-edit "$app" "an edit and an addition in a globbed folder" .
  rm "$app/lib/g2/x/n.dart"
  join_check glob-rm "$app" "a deletion in a globbed folder" .
  rm -rf "$app/analysis_options.yaml" "$app/lib/g2"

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

  pool_quiet "$work/quiet"
  pool_evict "$work/evict" "$warned" "$broken"
  pool_cold_tree "$work/cold"
  unset DARTQ_DART DARTQ_IDE DARTQ_LIBRARY_CACHE DARTQ_ANSWER_RECORD
}

# pool_quiet WORK — joins that give the server no work (a root the pool's
# roots already cover) answer as soon as the server proves it idle, not
# after a fixed wait, and print dart analyze's bytes.
pool_quiet() {
  local work="$1"
  rm -rf "$work"
  make_pkg "$work" quiet
  wf "$work/lib/a.dart" "int a() => 1;
void f() { int x = 's'; }
"
  wf "$work/lib/b.dart" "import 'a.dart';
int b() => a();
"
  wf "$work/test/t.dart" "import 'package:quiet/b.dart';
void main() { b(); }
"
  join_check q-file "$work" "a file founds the pool" lib/a.dart
  join_check q-pkg "$work" "the package joins it" .
  local aim
  for aim in lib test; do
    run_dartq_in "r20-q-$aim-timed" "$work" analyze --format json \
      --metrics-json "$EVIDENCE/r20-q-$aim.json" "$aim" >/dev/null
    json_check "$EVIDENCE/r20-q-$aim.json" "j['daemon_total_ms'] < 1000" \
      "a covered root ($aim) answers without the no-work wait"
    join_check "q-$aim" "$work" "a covered root ($aim)" "$aim"
  done
  history_stop
}

# served_check ID DESCRIPTION ROOT... — the pooled daemon serves exactly
# the ROOTs (its published served set), so the run before it joined or
# evicted as the scenario says instead of running a worktree's own daemon.
served_check() {
  local id="$1" what="$2"
  shift 2
  local served
  served="$(python3 -c 'import json, sys, glob
for path in glob.glob(sys.argv[1] + "/dartq/analyzer/daemons/*/served.json"):
    print(" ".join(sorted(json.load(open(path)))))' "$XDG_CACHE_HOME")"
  local want
  want="$(printf '%s\n' "$@" | sort | tr '\n' ' ' | sed 's/ $//')"
  assert_contains "$served" "$want" "$what: the pool serves exactly those roots"
  printf '%s\n' "$served" >"$EVIDENCE/r20-$id-served.txt"
}

# pool_evict WORK WARNED BROKEN — a two-root pool whose roots go cold at
# once: a root evicted, edited and joined again — and evicted and joined
# once more — prints dart analyze's bytes at every step, never the
# content the server held before the root left.
pool_evict() {
  local work="$1" warned="$2" broken="$3" name
  rm -rf "$work"
  for name in pa pb pc; do
    make_pkg "$work/$name" "$name"
    wf "$work/$name/lib/a.dart" "int a() => 1;
"
  done
  local pa pb pc
  pa="$(cd "$work/pa" && pwd -P)"
  pb="$(cd "$work/pb" && pwd -P)"
  pc="$(cd "$work/pc" && pwd -P)"
  export DARTQ_POOL=1 DARTQ_POOL_MAX_ROOTS=2 DARTQ_POOL_HOT_SECS=1
  history_clear
  join_check ev-a "$pa" "the pool's founding root" .
  join_check ev-b "$pb" "a second root joins" .
  join_check ev-c "$pc" "a third root evicts the second" .
  served_check ev-c "the third root's join" "$pa" "$pc"
  wf "$pb/lib/a.dart" "$broken"
  join_check ev-a2 "$pa" "the founding root after an edit to the evicted one" .
  join_check ev-b2 "$pb" "the evicted root joins again with its edit" .
  served_check ev-b2 "the evicted root's return" "$pa" "$pb"
  join_check ev-b3 "$pb" "the returned root once more" .
  join_check ev-c2 "$pc" "the third root evicts the returned one again" .
  served_check ev-c2 "the second eviction" "$pa" "$pc"
  wf "$pb/lib/a.dart" "$warned"
  join_check ev-b4 "$pb" "the evicted root joins again with another edit" .
  join_check ev-c3 "$pc" "the third root evicts it once more" .
  join_check ev-b5 "$pb" "the evicted root joins again unedited" .
  join_check ev-b6 "$pb" "one file of the returned root" lib/a.dart
  if history_has 'BUG'; then
    bad "no diff went missing across the evictions" "$(history_events | grep BUG | tail -3)"
  else
    ok "no diff went missing across the evictions"
  fi
  history_events >"$EVIDENCE/r20-evict-events.log"
  history_stop
  unset DARTQ_POOL DARTQ_POOL_MAX_ROOTS DARTQ_POOL_HOT_SECS
}

# pool_cold_tree WORK — a file of a large root founds the pool cold (no
# library-cache pack, so its capture loads and is written past the
# reply) and a file of another root joins while that write runs. A
# later daemon over both roots — no pool, the joined set's archive key —
# then reports an edit to the joined root's file, byte for byte as
# `dart analyze` does.
pool_cold_tree() {
  local work="$1"
  rm -rf "$work"
  mkdir -p "$work/.git"
  make_pkg "$work/w1" w1
  gen_files "$work/w1" 30000
  wf "$work/w1/lib/a.dart" "int a() => 1;
"
  make_pkg "$work/w2" w2
  wf "$work/w2/lib/b.dart" "int b() => 1;
"
  history_stop
  history_clear
  export DARTQ_POOL=1 DARTQ_ANSWER_RECORD=1
  run_dartq_in r20-cold-w1 "$work/w1" analyze --format json lib/a.dart >/dev/null
  run_dartq_in r20-cold-w2 "$work/w2" analyze --format json lib/b.dart >/dev/null
  served_check cold-join "the joining root" "$work/w1/lib/a.dart" "$work/w2/lib/b.dart"
  # The pool stays up: the cold capture's write lands, and an idle tick
  # takes it back, while it serves both files.
  history_wait_saved 0 || true
  sleep 3
  history_events >"$EVIDENCE/r20-cold-events.log"
  history_stop
  unset DARTQ_POOL
  join_check cold-both "$work" "a later daemon over both roots" w1/lib/a.dart w2/lib/b.dart
  history_stop
  wf "$work/w2/lib/b.dart" "int b() => 's';
"
  join_check cold-edit "$work" "an edit to the joined root, then both roots" \
    w1/lib/a.dart w2/lib/b.dart
  history_events >"$EVIDENCE/r20-cold-events.log"
  history_stop
  unset DARTQ_ANSWER_RECORD
}
