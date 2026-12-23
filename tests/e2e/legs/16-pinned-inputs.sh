# legs/16-pinned-inputs.sh — what the analyzer reads outside the walked
# tree: with no daemon up, `dartq analyze` must not answer from the
# library cache or an answered-turn record after an in-place edit of a
# hosted package in the pub cache, a git package in the pub cache, a
# path dependency outside the repository, or the SDK's own libraries —
# none of which a package config change announces. Each run reports the
# rows and the exit tier `dart analyze` reports over the same tree and
# SDK. A scratch pub cache (`PUB_CACHE`) and a clone of the SDK keep the
# real ones untouched. Last, an edit made and undone while the server
# analyzes (bytes, size and mtime put back) leaves no entries: the write
# proof sees the ctime move, through the event history and through the
# walk.
#
# Needs macOS (the event history and `cp -c`) and the real Dart SDK
# (DARTQ_DART_SDK); otherwise SKIP.

# pinned_check ID DESCRIPTION [live] — one run against the oracle: the
# exit tier and the rows match. The run finds no daemon up, or with
# `live` the one the last run left.
pinned_check() {
  local id="$1" what="$2"
  [ "${3:-}" = live ] || history_stop
  history_clear
  run_dartq_in "r16-$id" "$PINNED_APP" analyze --format json . >/dev/null
  local rc=$DQ_RC
  ( cd "$PINNED_APP" && "$PINNED_SDK/bin/dart" analyze --format=json . ) \
    >"$EVIDENCE/r16-$id-oracle.out" 2>/dev/null
  local oracle_rc=$?
  assert_eq "$rc" "$oracle_rc" "$what: the exit tier matches dart analyze"
  if [ "$(history_rows "$EVIDENCE/r16-$id.out")" = "$(history_rows "$EVIDENCE/r16-$id-oracle.out")" ]; then
    ok "$what: the rows match dart analyze"
  else
    bad "$what: the rows match dart analyze" \
      "$(diff <(history_rows "$EVIDENCE/r16-$id.out") <(history_rows "$EVIDENCE/r16-$id-oracle.out") | head -5)"
  fi
  if history_has 'analyzer pid .* started'; then
    pinned_wait_saved || true
  fi
}

# pinned_wait_saved — until the daemon logged what it wrote after the
# reply: a library-cache verdict or a saved record.
pinned_wait_saved() {
  for _ in $(seq 600); do
    [ "$(history_events | grep -c 'library cache \(saved\|not saved\)\|answer record saved')" -gt 0 ] && return 0
    sleep 0.2
  done
  return 1
}

# pinned_served ID DESCRIPTION PATTERN — the last run answered without a
# server (PATTERN names the hit) or, with PATTERN `-`, started one.
pinned_served() {
  if [ "$3" = - ]; then
    if history_has 'analyzer pid .* started'; then
      ok "$2: the server analyzed"
    else
      bad "$2: the server analyzed" "$(history_events | grep -E 'hit|miss' | tail -1)"
    fi
  elif history_has "$3" && ! history_has 'analyzer pid .* started'; then
    ok "$2: answered without a server"
  else
    bad "$2: answered without a server" "$(history_events | grep -E 'hit|miss' | tail -1)"
  fi
}

# pinned_edit FILE TEXT — rewrites FILE in place (same inode).
pinned_edit() {
  printf '%s' "$2" >"$1"
}

# pinned_tree — the app, its dependencies and the SDK clone, fresh.
pinned_tree() {
  rm -rf "$PINNED_WORK"
  mkdir -p "$PINNED_WORK"
  PINNED_SDK="$PINNED_WORK/sdk"
  cp -Rc "$DARTQ_DART_SDK" "$PINNED_SDK" 2>/dev/null || return 1
  export PUB_CACHE="$PINNED_WORK/pub-cache"
  PINNED_FOO="$PUB_CACHE/hosted/pub.dev/foo-1.0.0"
  PINNED_BAR="$PUB_CACHE/git/bar-0123456789abcdef"
  PINNED_OUT="$PINNED_WORK/outside/out"
  PINNED_APP="$PINNED_WORK/repo/app"
  local pkg
  for pkg in "$PINNED_FOO:foo" "$PINNED_BAR:bar" "$PINNED_OUT:out"; do
    wf "${pkg%%:*}/pubspec.yaml" "name: ${pkg##*:}
environment:
  sdk: ^3.5.0
"
  done
  wf "$PINNED_FOO/lib/foo.dart" "int f() => 1;
"
  wf "$PINNED_BAR/lib/bar.dart" "int g() => 1;
"
  wf "$PINNED_OUT/lib/out.dart" "int o() => 1;
"
  wf "$PINNED_APP/pubspec.yaml" "name: app
environment:
  sdk: ^3.5.0
"
  local entry packages='{"name": "app", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"}'
  for entry in "foo:$PINNED_FOO" "bar:$PINNED_BAR" "out:$PINNED_OUT"; do
    packages="$packages, {\"name\": \"${entry%%:*}\", \"rootUri\": \"file://${entry#*:}\", \"packageUri\": \"lib/\", \"languageVersion\": \"3.5\"}"
  done
  wf "$PINNED_APP/.dart_tool/package_config.json" "{
  \"configVersion\": 2,
  \"packages\": [$packages],
  \"generator\": \"dartq-e2e\"
}"
  wf "$PINNED_APP/lib/l.dart" "import 'dart:math' as m;
import 'package:foo/foo.dart';
import 'package:bar/bar.dart';
import 'package:out/out.dart';
int s = f() + g() + o();
int p = m.dqPinnedProbe();
"
  for i in $(seq 0 39); do
    wf "$PINNED_APP/lib/src/f$i.dart" "int f$i() => $i;
"
  done
  git -C "$PINNED_WORK/repo" init -q
  return 0
}

legs_16_run() {
  leg_begin pinned-inputs "edits outside the walked tree reach daemon-less answers"
  if [ "$(uname -s)" != Darwin ]; then
    skip "the event history and file clones are macOS-only"
    return
  fi
  if [ ! -x "$DARTQ_DART_SDK/bin/dart" ]; then
    skip "no Dart SDK at $DARTQ_DART_SDK"
    return
  fi
  PINNED_WORK="$E2E_WORK/pinned"
  if ! pinned_tree; then
    skip "the SDK cannot be cloned"
    return
  fi
  export DARTQ_DART="$PINNED_SDK/bin/dart"

  # The library cache.
  export DARTQ_LIBRARY_CACHE=1 DARTQ_ANSWER_RECORD=0
  pinned_check seed "the first run"
  pinned_check same "an unchanged tree"
  pinned_served same "an unchanged tree" 'library cache hit'
  pinned_edit "$PINNED_FOO/lib/foo.dart" "String f() => 'x';
"
  pinned_check hosted "a hosted package's signature edited in place"
  pinned_served hosted "a hosted package's signature edited in place" -
  pinned_edit "$PINNED_BAR/lib/bar.dart" "String g() => 'y';
"
  pinned_check git "a git package edited in place"
  pinned_served git "a git package edited in place" -
  pinned_edit "$PINNED_OUT/lib/out.dart" "String o() => 'z';
"
  pinned_check outside "a path dependency outside the repository edited"
  pinned_served outside "a path dependency outside the repository edited" -
  printf 'int dqPinnedProbe() => 1;\n' >>"$PINNED_SDK/lib/math/math.dart"
  pinned_check sdk "the SDK's dart:math edited in place"
  pinned_served sdk "the SDK's dart:math edited in place" -
  pinned_check settled "the edited tree unchanged"
  pinned_served settled "the edited tree unchanged" 'library cache hit'

  # A live server: an ask re-stats the pinned inputs and restarts it.
  pinned_edit "$PINNED_FOO/lib/foo.dart" "num f() => 1;
"
  pinned_check live-seed "a run that leaves its server up"
  pinned_edit "$PINNED_FOO/lib/foo.dart" "String f() => 'x';
"
  pinned_check live "a hosted package edited under a live server" live
  if history_has 'analyzer pid .* stopped (rebuild)'; then
    ok "a hosted package edited under a live server: the server restarted"
  else
    bad "a hosted package edited under a live server: the server restarted" \
      "$(history_events | tail -3)"
  fi

  # The answered-turn record: no workspace file moves.
  export DARTQ_LIBRARY_CACHE=0 DARTQ_ANSWER_RECORD=1
  pinned_check record-seed "a record's first run"
  pinned_check record-same "a record over an unchanged tree"
  pinned_served record-same "a record over an unchanged tree" 'answer record hit'
  pinned_edit "$PINNED_FOO/lib/foo.dart" "int f() => 1;
"
  pinned_check record-hosted "a record after a hosted package's edit"
  pinned_served record-hosted "a record after a hosted package's edit" -
  sed -i '' 's/int dqPinnedProbe() => 1;/String dqPinnedProbe() => "";/' "$PINNED_SDK/lib/math/math.dart"
  pinned_check record-sdk "a record after the SDK's edit"
  pinned_served record-sdk "a record after the SDK's edit" -

  # A library-cache hit records its answer: a tree the library cache
  # covers but no record holds answers from a record from the next run.
  export DARTQ_LIBRARY_CACHE=1 DARTQ_ANSWER_RECORD=0
  pinned_check both-seed "the library cache's run over the edited SDK"
  pinned_check both-covered "the library cache over the edited SDK"
  pinned_served both-covered "the library cache over the edited SDK" 'library cache hit'
  export DARTQ_ANSWER_RECORD=1
  rm -f "$XDG_CACHE_HOME"/dartq/analyzer/caches/*/answers/*.answer
  pinned_check both-library "a covered tree with no record"
  pinned_served both-library "a covered tree with no record" 'library cache hit'
  if history_has 'answer record saved'; then
    ok "a covered tree with no record: the library-cache hit is recorded"
  else
    bad "a covered tree with no record: the library-cache hit is recorded" \
      "$(history_events | tail -3)"
  fi
  pinned_check both-record "the covered tree again"
  pinned_served both-record "the covered tree again" 'answer record hit'

  # An edit undone while the server analyzes: the capture is taken
  # (the probe's miss is logged) before the server starts, the edit and
  # its undo land before it settles.
  export DARTQ_LIBRARY_CACHE=1 DARTQ_ANSWER_RECORD=0
  python3 - "$PINNED_APP/lib/src" <<'PYEOF'
import sys
for i in range(40, 2000):
    with open(f"{sys.argv[1]}/f{i}.dart", "w") as out:
        out.write(f"import 'f{i - 1}.dart';\nint f{i}() => {i} + f{i - 1}();\n")
PYEOF
  local history
  for history in 1 0; do
    history_stop
    history_clear
    wf "$PINNED_APP/lib/src/g.dart" "int g$history = 0;
"
    ( cd "$PINNED_APP" && DARTQ_TREE_HISTORY=$history "$DARTQ" analyze --format json . \
      >"$EVIDENCE/r16-undo-$history.out" 2>"$EVIDENCE/r16-undo-$history.err" ) &
    local ask=$!
    # The client's probe misses first, then the daemon's: its capture.
    for _ in $(seq 1200); do
      [ "$(history_events | grep -c 'library cache miss')" -ge 2 ] && break
      sleep 0.05
    done
    python3 - "$PINNED_APP/lib/src/f7.dart" <<'PYEOF'
import os, sys
path = sys.argv[1]
st = os.stat(path)
original = open(path, "rb").read()
open(path, "wb").write(b"int f7() => 'not an int';\n".ljust(len(original))[: len(original)])
open(path, "wb").write(original)
os.utime(path, ns=(st.st_atime_ns, st.st_mtime_ns))
PYEOF
    wait "$ask"
    pinned_wait_saved || true
    if history_has 'library cache not saved (the tree moved during the analysis)'; then
      ok "an edit undone during the analysis (history $history): no entries written"
    else
      bad "an edit undone during the analysis (history $history): no entries written" \
        "$(history_events | grep -E 'library cache|tree ' | tail -3)"
    fi
    pinned_check "undo-$history" "the run after the undone edit (history $history)"
  done
  history_stop
  cat "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/events.log >"$EVIDENCE/r16-events.log" 2>/dev/null
  unset DARTQ_LIBRARY_CACHE DARTQ_ANSWER_RECORD DARTQ_DART PUB_CACHE
}
