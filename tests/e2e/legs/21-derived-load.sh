# legs/21-derived-load.sh — the library cache's derived loads: a load
# that follows another over the same tree keys only what moved
# (`Workspace::derive`). Under DARTQ_LIBRARY_CACHE_VERIFY=1 every derived
# load is held to a full one and a difference is logged as a BUG. After
# each kind of edit — an API, a body, an import added and removed, an
# export, a cycle, a part directive, a pubspec, an options file, a linked
# file, a BOM, a language version comment, two files at once — a run with
# no daemon up and a run the live daemon answers each report the rows and
# the exit tier `dart analyze` reports, and no load differed from a full
# one. The edits a derivation takes say so in the events log.
#
# Needs macOS (the event history the daemon-less load replays) and the
# real Dart SDK (DARTQ_DART_SDK); otherwise SKIP.

# derived_run ID DESCRIPTION [live] — one run against the oracle, with
# no daemon up (or, with `live`, the one the last run left).
derived_run() {
  local id="$1" what="$2"
  [ "${3:-}" = live ] || history_stop
  history_clear
  run_dartq_in "r21-$id" "$DERIVED_PKG" analyze --format json . >/dev/null
  local rc=$DQ_RC
  ( cd "$DERIVED_PKG" && "$DARTQ_DART_SDK/bin/dart" analyze --format=json . ) \
    >"$EVIDENCE/r21-$id-oracle.out" 2>/dev/null
  local oracle_rc=$?
  assert_eq "$rc" "$oracle_rc" "$what: the exit tier matches dart analyze"
  if [ "$(history_rows "$EVIDENCE/r21-$id.out")" = "$(history_rows "$EVIDENCE/r21-$id-oracle.out")" ]; then
    ok "$what: the rows match dart analyze"
  else
    bad "$what: the rows match dart analyze" \
      "$(diff <(history_rows "$EVIDENCE/r21-$id.out") <(history_rows "$EVIDENCE/r21-$id-oracle.out") | head -5)"
  fi
  # What a started daemon writes after the reply loads the tree again.
  if history_has 'analyzer pid .* started'; then
    pinned_wait_saved || true
  fi
  if history_has 'BUG'; then
    bad "$what: every derived load is the full one" "$(history_events | grep BUG | head -2)"
  else
    ok "$what: every derived load is the full one"
  fi
}

# derived_step ID DESCRIPTION DERIVES — derived_run with no daemon up,
# then once more under the live daemon; DERIVES `yes` when the
# daemon-less load must have derived from the last one.
derived_step() {
  derived_run "$1" "$2"
  if [ "$3" = yes ]; then
    if history_has 'load [0-9]* ms (derived'; then
      ok "$2: the load derived from the last one"
    else
      bad "$2: the load derived from the last one" "$(history_events | grep 'library cache' | tail -1)"
    fi
  fi
  # Asked again over the same tree: the daemon the run started (if it
  # missed) loads it again after its own last load.
  derived_run "$1-live" "$2 (asked again)" live
}

legs_21_run() {
  leg_begin derived-load "a derived library-cache load is the full load"
  if [ "$(uname)" != Darwin ]; then
    skip "the event history needs macOS"
    return
  fi
  if [ ! -x "$DARTQ_DART_SDK/bin/dart" ]; then
    skip "no Dart SDK at $DARTQ_DART_SDK"
    return
  fi
  local work="$E2E_WORK/derived"
  rm -rf "$work"
  mkdir -p "$work/.git"
  DERIVED_PKG="$work/app"
  make_pkg "$DERIVED_PKG" app
  wf "$DERIVED_PKG/lib/a.dart" "import 'b.dart';
int a() => b();
"
  wf "$DERIVED_PKG/lib/b.dart" "import 'package:app/c.dart';
int b() { return c(); }
"
  wf "$DERIVED_PKG/lib/c.dart" "int c() { return 1; }
"
  wf "$DERIVED_PKG/lib/d.dart" "library d;
part 'd_part.dart';
"
  wf "$DERIVED_PKG/lib/d_part.dart" "part of 'd.dart';
int d = 1;
"
  wf "$DERIVED_PKG/lib/e.dart" "import 'gone.dart';
int e = 1;
"
  export DARTQ_DART="$DARTQ_DART_SDK/bin/dart" DARTQ_IDE=0 DARTQ_LIBRARY_CACHE=1 \
    DARTQ_ANSWER_RECORD=0 DARTQ_LIBRARY_CACHE_VERIFY=1
  history_stop

  derived_run seed "the first run"
  pinned_wait_saved || true
  derived_run seed-again "the unchanged tree"
  wf "$DERIVED_PKG/lib/c.dart" "int c() { return 2; }
"
  derived_step body "a body edited" yes
  wf "$DERIVED_PKG/lib/c.dart" "String c() => 'c';
int c2() => 3;
"
  derived_step api "an API edited (b's call no longer types)" yes
  wf "$DERIVED_PKG/lib/a.dart" "import 'b.dart';
import 'c.dart';
int a() => b() + c2();
"
  derived_step import-added "an import added" yes
  wf "$DERIVED_PKG/lib/b.dart" "int b() { return 1; }
"
  derived_step import-removed "an import removed" yes
  wf "$DERIVED_PKG/lib/c.dart" "export 'b.dart';
int c() => 2;
int c2() => 3;
"
  derived_step export "an export added" yes
  wf "$DERIVED_PKG/lib/b.dart" "import 'a.dart';
int b() { return a2; }
"
  derived_step cycle "a cycle made (b reads a name a lacks)" yes
  wf "$DERIVED_PKG/lib/a.dart" "import 'b.dart';
import 'c.dart';
int a() => b() + c2();
int a2 = 1;
"
  derived_step cycle-api "the cycle's other side edited" yes
  wf "$DERIVED_PKG/lib/d.dart" "library d;
"
  derived_step part-removed "a part directive removed" no
  wf "$DERIVED_PKG/lib/d.dart" "library d;
part 'd_part.dart';
"
  derived_step part-back "the part directive back" no
  wf "$DERIVED_PKG/lib/e.dart" "import 'gone.dart';
import 'also_gone.dart';
int e = 1;
"
  derived_step missing "a second missing import" yes
  wf "$DERIVED_PKG/lib/c.dart" "$(printf '\357\273\277')int c() => 2;
int c2() => 3;
"
  derived_step bom "a BOM" no
  wf "$DERIVED_PKG/lib/c.dart" "int c() => 2;
int c2() => 3;
"
  derived_step bom-gone "the BOM gone" no
  wf "$DERIVED_PKG/lib/a.dart" "// @dart=2.19
import 'b.dart';
import 'c.dart';
int a() => b() + c2();
int a2 = 1;
"
  derived_step version "a language version comment" no
  wf "$DERIVED_PKG/analysis_options.yaml" "linter:
  rules:
    - avoid_print
"
  wf "$DERIVED_PKG/lib/p.dart" "void p() => print('p');
"
  derived_step options "an options file edited, a file added" no
  wf "$DERIVED_PKG/lib/p.dart" "void p() => print('q');
"
  derived_step options-after "a body edited under the new options" yes
  ln -s c.dart "$DERIVED_PKG/lib/c_link.dart"
  derived_step link "a link to a Dart file" no
  wf "$DERIVED_PKG/lib/c.dart" "int c() => 4;
int c2() => 3;
"
  derived_step link-target "the linked file edited" yes
  wf "$DERIVED_PKG/lib/b.dart" "import 'a.dart';
int b() { return a2 + 1; }
"
  wf "$DERIVED_PKG/lib/d_part.dart" "part of 'd.dart';
int d = 'one';
"
  derived_step two "two files edited at once" yes
  wf "$DERIVED_PKG/pubspec.yaml" "name: app
environment:
  sdk: ^3.6.0
"
  derived_step pubspec "the pubspec edited" no
  history_stop
  unset DARTQ_DART DARTQ_IDE DARTQ_LIBRARY_CACHE DARTQ_ANSWER_RECORD DARTQ_LIBRARY_CACHE_VERIFY
}
