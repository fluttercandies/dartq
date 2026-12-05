# legs/14-gate.sh — the job gate counts running jobs, not residents:
# under `max_concurrent: 1`, two worktrees analyzed in turn keep both
# resident analyzers (neither releases the other), every re-run answers
# hot, and a ledger sampler never sees more jobs running than the cap.
#
# Needs the real Dart SDK (`dart pub get --offline` resolves the
# dependency-free fixtures); otherwise SKIP.

# gate_now_ms — wall clock in milliseconds.
gate_now_ms() {
  python3 -c 'import time; print(int(time.time() * 1000))'
}

# gate_sampler LEDGER STOP OUT — until STOP exists, samples the ledger's
# holder records every 20 ms and writes the most slot holders seen at
# once to OUT. A slot holder is a job running (an idle resident holds
# memory only).
gate_sampler() {
  python3 - "$1" "$2" "$3" <<'PYEOF'
import glob, json, os, sys, time
ledger, stop, out = sys.argv[1:]
most = 0
while not os.path.exists(stop):
    running = 0
    for path in glob.glob(os.path.join(ledger, "h-*.json")):
        try:
            with open(path) as f:
                running += bool(json.load(f).get("slot"))
        except (OSError, ValueError):
            pass
    most = max(most, running)
    time.sleep(0.02)
with open(out, "w") as f:
    f.write(str(most))
PYEOF
}

legs_14_run() {
  leg_begin gate-residents "max_concurrent 1: two worktrees' residents live side by side, re-runs answer hot, running jobs never exceed the cap"
  local dart="$DARTQ_DART_SDK/bin/dart"
  if [ ! -x "$dart" ]; then
    skip "real Dart SDK not found at $DARTQ_DART_SDK (set DARTQ_DART_SDK)"
    return
  fi
  local base="$E2E_WORK/gate" tree
  for tree in a b; do
    wf "$base/$tree/pubspec.yaml" "name: gate_$tree
environment:
  sdk: ^3.5.0
"
    wf "$base/$tree/lib/broken.dart" 'int f() => "s";
'
    gen_files "$base/$tree" 300
    if ! ( cd "$base/$tree" && "$dart" pub get --offline ) >"$EVIDENCE/gate-pubget-$tree.log" 2>&1; then
      skip "the fixture does not resolve offline (see gate-pubget-$tree.log)"
      return
    fi
  done

  local ledger="$XDG_CACHE_HOME/dartq/ledger" stop="$E2E_WORK/gate.stop" most="$E2E_WORK/gate.most"
  gate_sampler "$ledger" "$stop" "$most" &
  local sampler=$!
  local round started took
  for round in 1 2 3; do
    for tree in a b; do
      local id="gate-$tree-$round"
      started="$(gate_now_ms)"
      # One daemon per worktree (the pool would serve both from one),
      # calm injected memory: only the count rule may decide.
      ( cd "$base/$tree" && DARTQ_DART="$dart" DARTQ_MAX_CONCURRENT=1 DARTQ_POOL=0 \
          DARTQ_MEMORY_PRESSURE=normal DARTQ_MEMORY_AVAILABLE_BYTES=$((64 << 30)) \
          "$DARTQ" analyze --format json . ) >"$EVIDENCE/$id.out" 2>"$EVIDENCE/$id.err"
      echo "$?" >"$EVIDENCE/$id.rc"
      took=$(($(gate_now_ms) - started))
      echo "$took" >"$EVIDENCE/$id.ms"
      assert_not_contains "$(err_of "$id")" "to make room" "$tree round $round releases no resident"
      if [ "$round" = 1 ]; then
        assert_contains "$(cat "$EVIDENCE/$id.out")" "return_of_invalid_type" "$tree round 1 reports the fixture's error"
      else
        if cmp -s "$EVIDENCE/$id.out" "$EVIDENCE/gate-$tree-1.out"; then
          ok "$tree round $round answers round 1's bytes"
        else
          bad "$tree round $round answers round 1's bytes" "$(head -c 200 "$EVIDENCE/$id.out")"
        fi
        if [ "$took" -le 1000 ]; then
          ok "$tree round $round answers hot (${took} ms)"
        else
          bad "$tree round $round answers hot" "${took} ms"
        fi
      fi
    done
  done
  touch "$stop"
  wait "$sampler"
  local seen
  seen="$(cat "$most" 2>/dev/null)"
  if [ "${seen:-0}" -ge 1 ] && [ "$seen" -le 1 ]; then
    ok "at most one job ran at a time (the sampler saw $seen)"
  else
    bad "at most one job ran at a time" "the sampler saw ${seen:-nothing}"
  fi
  local residents
  residents="$(pgrep -f "resident-serve $XDG_CACHE_HOME" | wc -l | tr -d ' ')"
  assert_eq "$residents" 2 "both residents live"
  local pid
  for pid in $(pgrep -f "resident-serve $XDG_CACHE_HOME"); do
    kill "$pid" 2>/dev/null
    for _ in $(seq 100); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.1
    done
  done
}
