# legs/13-orphans.sh — no dartq process leaves an orphan behind, whatever
# kills it: `kill -9` of the resident analyze daemon (its analysis server
# and plugin host), of a `dartq test` run (its runner and the runner's
# children), and of a `dartq flutter` build wrapper (the flutter tool and
# its children) takes every descendant down within 2 s — the guard
# (`dartq __guard`) sees the owner die and reaps its record. When the
# guard dies too, `dartq doctor processes` lists the survivor as an
# orphan, `--kill-orphans` reaps it, and so does the next dartq command's
# startup sweep.
#
# The analyze and test legs need the real Dart SDK on the verified 3.12
# line with analysis_server_plugin 0.3.14 and package:test in the pub
# cache (`dart pub get --offline`); otherwise SKIP. The flutter and
# doctor legs run hermetically over a fake flutter.

# orphans_tree PID — PID's descendants, from one ps snapshot.
orphans_tree() {
  ps -axo pid=,ppid= | python3 -c "
import sys
rows = [tuple(map(int, line.split())) for line in sys.stdin if line.strip()]
tree, frontier = [], [$1]
while frontier:
    pid = frontier.pop()
    for child, parent in rows:
        if parent == pid:
            tree.append(child)
            frontier.append(child)
print(' '.join(map(str, tree)))
"
}

# orphans_gone PIDS... — waits up to 2 s for every pid to exit; prints
# the survivors (empty when all went).
orphans_gone() {
  local alive pid
  for _ in $(seq 40); do
    alive=""
    for pid in "$@"; do
      kill -0 "$pid" 2>/dev/null && alive="$alive $pid"
    done
    [ -z "$alive" ] && break
    sleep 0.05
  done
  printf '%s' "$alive"
}

# orphans_wait_for PATTERN — waits up to 60 s for a process whose command
# line matches PATTERN; prints its pid.
orphans_wait_for() {
  local pid
  for _ in $(seq 600); do
    pid="$(pgrep -f "$1" | head -1)"
    [ -n "$pid" ] && { printf '%s' "$pid"; return; }
    sleep 0.1
  done
}

# orphans_kill9 DESCRIPTION OWNER MIN — kill -9 OWNER, then every
# descendant it had (at least MIN of them, the guard included) must be
# gone within 2 s.
orphans_kill9() {
  local desc="$1" owner="$2" min="$3" tree left
  tree="$(orphans_tree "$owner")"
  # shellcheck disable=SC2086
  if [ "$(set -- $tree; echo $#)" -lt "$min" ]; then
    bad "$desc: the owner has its children" "tree of $owner: [$tree] ($(ps -o command= -p "$owner"))"
  fi
  kill -9 "$owner"
  # shellcheck disable=SC2086
  left="$(orphans_gone $tree)"
  if [ -z "$left" ]; then
    ok "$desc: every descendant exits within 2 s of kill -9"
  else
    bad "$desc: every descendant exits within 2 s of kill -9" "alive: $(ps -o pid=,command= -p "$(echo $left | tr ' ' ',')")"
    # shellcheck disable=SC2086
    kill -9 $left 2>/dev/null
  fi
}

legs_13_run() {
  # The fake flutter: two sleeping children, then wait.
  local fake="$E2E_WORK/orphans/fake-flutter"
  wf "$fake" '#!/bin/sh
sleep 307 &
sleep 308 &
wait
'
  chmod +x "$fake"
  local build="$E2E_WORK/orphans/build"
  mkdir -p "$build"

  leg_begin orphans-flutter "kill -9 of a dartq flutter build wrapper takes the flutter tool down"
  ( cd "$build" && DARTQ_FLUTTER="$fake" exec "$DARTQ" flutter build apk ) >"$EVIDENCE/orphans-flutter.out" 2>&1 &
  local wrapper=$!
  if [ -z "$(orphans_wait_for 'sleep 308')" ]; then
    bad "the fake flutter started" "$(cat "$EVIDENCE/orphans-flutter.out")"
  else
    orphans_kill9 "flutter" "$wrapper" 4
  fi

  leg_begin orphans-doctor "doctor lists an orphan its guard did not live to reap; --kill-orphans and the startup sweep reap it"
  local guard child
  ( cd "$build" && DARTQ_FLUTTER="$fake" exec "$DARTQ" flutter build apk ) >"$EVIDENCE/orphans-doctor.out" 2>&1 &
  wrapper=$!
  child="$(orphans_wait_for "$fake build")"
  guard="$(pgrep -P "$wrapper" -f __guard | head -1)"
  if [ -z "$child" ] || [ -z "$guard" ]; then
    bad "the wrapper runs its flutter and its guard" "flutter [$child] guard [$guard]"
  else
    kill -9 "$guard"
    kill -9 "$wrapper"
    sleep 0.3
    "$DARTQ" doctor processes >"$EVIDENCE/orphans-doctor-list.out" 2>"$EVIDENCE/orphans-doctor-list.err"
    assert_eq "$?" 0 "doctor processes exits 0"
    if python3 -c "
import json, sys
rows = [json.loads(line) for line in open('$EVIDENCE/orphans-doctor-list.out') if line.strip()]
sys.exit(0 if any(r['pid'] == $child and r['orphan'] and r['role'] == 'flutter' for r in rows) else 1)
"; then
      ok "doctor lists the flutter as an orphan"
    else
      bad "doctor lists the flutter as an orphan" "$(cat "$EVIDENCE/orphans-doctor-list.out")"
    fi
    "$DARTQ" doctor processes --kill-orphans >"$EVIDENCE/orphans-doctor-kill.out" 2>&1
    assert_eq "$(orphans_gone "$child")" "" "--kill-orphans reaps it"
  fi
  # The startup sweep: the same orphan, reaped by an unrelated command.
  ( cd "$build" && DARTQ_FLUTTER="$fake" exec "$DARTQ" flutter build apk ) >"$EVIDENCE/orphans-sweep.out" 2>&1 &
  wrapper=$!
  child="$(orphans_wait_for "$fake build")"
  guard="$(pgrep -P "$wrapper" -f __guard | head -1)"
  if [ -n "$child" ] && [ -n "$guard" ]; then
    kill -9 "$guard"
    kill -9 "$wrapper"
    sleep 0.3
    "$DARTQ" version >/dev/null 2>&1
    assert_eq "$(orphans_gone "$child")" "" "the next dartq command's startup sweep reaps it"
  else
    bad "the wrapper runs its flutter and its guard" "flutter [$child] guard [$guard]"
  fi
  pkill -9 -f 'sleep 30[78]' 2>/dev/null

  local dart="$DARTQ_DART_SDK/bin/dart"
  leg_begin orphans-analyze "kill -9 of the resident analyze daemon takes its server and plugin host down"
  if [ ! -x "$dart" ]; then
    skip "real Dart SDK not found at $DARTQ_DART_SDK (set DARTQ_DART_SDK)"
  else
    case "$(head -1 "$DARTQ_DART_SDK/version")" in
      3.12.*)
        local ws="$E2E_WORK/orphans/plugged"
        wf "$ws/pubspec.yaml" 'name: orphans_ws
environment:
  sdk: ^3.12.0
'
        wf "$ws/analysis_options.yaml" 'plugins:
  probe:
    path: tools/probe
'
        wf "$ws/tools/probe/pubspec.yaml" 'name: probe
environment:
  sdk: ^3.12.0
dependencies:
  analysis_server_plugin: ^0.3.14
'
        wf "$ws/tools/probe/lib/main.dart" "import 'package:analysis_server_plugin/plugin.dart';
import 'package:analysis_server_plugin/registry.dart';

final plugin = _Probe();

class _Probe extends Plugin {
  @override
  String get name => 'probe';

  @override
  void register(PluginRegistry registry) {}
}
"
        wf "$ws/lib/a.dart" 'int a() => 1;
'
        if ! ( cd "$ws" && "$dart" pub get --offline ) >"$EVIDENCE/orphans-pubget.log" 2>&1; then
          skip "the plugin fixture does not resolve offline (see orphans-pubget.log)"
        else
          # Calm injected memory: the resident must outlive the run for
          # the kill to find it, whatever pressure the host reads.
          ( cd "$ws" && DARTQ_DART="$dart" DARTQ_MEMORY_PRESSURE=normal DARTQ_MEMORY_AVAILABLE_BYTES=$((64 << 30)) \
              "$DARTQ" analyze --stats . ) >"$EVIDENCE/orphans-analyze.out" 2>"$EVIDENCE/orphans-analyze.err"
          assert_contains "$(err_of orphans-analyze)" "plugin sidecar on" "the run hosts its plugin"
          local daemon
          daemon="$(pgrep -f "resident-serve $XDG_CACHE_HOME" | head -1)"
          if [ -z "$daemon" ]; then
            bad "the resident daemon lives after the run" "$(err_of orphans-analyze | tail -3)"
          else
            # The guard, the analysis server and the plugin host.
            orphans_kill9 "analyze daemon" "$daemon" 3
          fi
        fi
        ;;
      *) skip "Dart $(head -1 "$DARTQ_DART_SDK/version") is not the verified 3.12 line" ;;
    esac
  fi

  leg_begin orphans-test "kill -9 of a dartq test run takes its runner tree down"
  if [ ! -x "$dart" ]; then
    skip "real Dart SDK not found at $DARTQ_DART_SDK (set DARTQ_DART_SDK)"
  else
    local tp="$E2E_WORK/orphans/slow"
    wf "$tp/pubspec.yaml" 'name: orphans_slow
environment:
  sdk: ^3.5.0
dev_dependencies:
  test: any
'
    wf "$tp/test/slow_test.dart" "import 'package:test/test.dart';

void main() {
  test('slow', () => Future<void>.delayed(const Duration(seconds: 300)),
      timeout: Timeout.none);
}
"
    if ! ( cd "$tp" && "$dart" pub get --offline ) >"$EVIDENCE/orphans-test-pubget.log" 2>&1; then
      skip "package:test does not resolve offline (see orphans-test-pubget.log)"
    else
      ( cd "$tp" && DARTQ_DART="$dart" exec "$DARTQ" test --no-cache ) >"$EVIDENCE/orphans-test.out" 2>&1 &
      local run=$!
      # The runner is up once the guard has a child to watch.
      for _ in $(seq 600); do
        [ -n "$(pgrep -P "$run" -f __guard)" ] && [ "$(set -- $(orphans_tree "$run"); echo $#)" -ge 3 ] && break
        sleep 0.1
      done
      orphans_kill9 "test run" "$run" 3
    fi
  fi
}
