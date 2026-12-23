# legs/17-test-faces.sh — every forwarding face's `test` line is
# `dartq test`: `dartq flutter test`, `dartq fvm flutter test`, `dartq fvm
# dart test` and the `flutter`/`dart` PATH shims (a link named after the
# tool).
#   * hermetic (fake tools that record their argv): a line the engine
#     cannot run hands the face's own route the line verbatim, with one
#     `dartq: delegating to … — <reason>` line on stderr and the tool's
#     exit code; a non-`test` line never enters the engine;
#   * real SDK: each face's run of a green and a red suite prints the
#     stock runner's stdout byte for byte with its exit code, carries the
#     engine's `--stats` line, and a rerun replays from the result cache.

# fake_tool PATH LOG — a tool stand-in that appends its argv to LOG and
# exits 3 (an exit code no real runner path here produces by itself).
fake_tool() {
  wf "$1" "#!/bin/sh
printf '%s\n' \"\$*\" >>'$2'
exit 3
"
  chmod +x "$1"
}

# face_run ID DIR FACE ARGS... — one face's run in DIR: FACE is `flutter`,
# `fvm-flutter`, `fvm-dart`, `flutter-shim`, `dart-shim` or `test` (plain
# `dartq test`); captures like run_dartq_in.
face_run() {
  local id="$1" dir="$2" face="$3"; shift 3
  local cmd
  case "$face" in
    flutter) cmd=("$DARTQ" flutter test) ;;
    fvm-flutter) cmd=("$DARTQ" fvm flutter test) ;;
    fvm-dart) cmd=("$DARTQ" fvm dart test) ;;
    flutter-shim) cmd=("$E2E_WORK/faces-shims/flutter" test) ;;
    dart-shim) cmd=("$E2E_WORK/faces-shims/dart" test) ;;
    test) cmd=("$DARTQ" test) ;;
  esac
  local rc=0
  ( cd "$dir" && "${cmd[@]}" "$@" ) >"$EVIDENCE/$id.out" 2>"$EVIDENCE/$id.err" || rc=$?
  echo "$rc" >"$EVIDENCE/$id.rc"
  DQ_RC=$rc
}

# oracle_run ID DIR CMD... — the stock tool's run, captured the same way.
oracle_run() {
  local id="$1" dir="$2"; shift 2
  local rc=0
  ( cd "$dir" && "$@" ) >"$EVIDENCE/$id.out" 2>"$EVIDENCE/$id.err" || rc=$?
  echo "$rc" >"$EVIDENCE/$id.rc"
  DQ_RC=$rc
}

legs_17_run() {
  local base="$E2E_WORK/faces"
  mkdir -p "$base" "$E2E_WORK/faces-shims"
  ln -s "$DARTQ" "$E2E_WORK/faces-shims/flutter"
  ln -s "$DARTQ" "$E2E_WORK/faces-shims/dart"

  # --- 17.1 fallbacks: the face's own route, the line verbatim -----------
  leg_begin test-faces-fallback "a line the engine cannot run reaches the face's tool verbatim, with the reason"
  local pkg="$base/pkg" log="$base/argv.log"
  make_pkg "$pkg" "pkg"
  wf "$pkg/test/a_test.dart" 'void main() {}
'
  wf "$pkg/integration_test/app_test.dart" 'void main() {}
'
  fake_tool "$base/bin/flutter" "$log"
  fake_tool "$base/bin/dart" "$log"
  local case face reason line
  # face|reason|line — the line after `test`.
  for case in \
    "flutter|tool-only options requested|--coverage test/a_test.dart" \
    "fvm-flutter|tool-only options requested|-d emulator-5554 test/a_test.dart" \
    "flutter-shim|integration_test suites present|integration_test/app_test.dart" \
    "fvm-flutter|integration_test suites present|integration_test" \
    "flutter-shim|unrecognized arguments|--watch" \
    "fvm-dart|tool-only options requested|-p chrome test/a_test.dart" \
    "dart-shim|tool-only options requested|--coverage=cov test/a_test.dart" \
    "fvm-dart|unrecognized arguments|--no-such-flag"; do
    IFS='|' read -r face reason line <<<"$case"
    : >"$log"
    local id="faces-fb-$face-$(printf '%s' "$line" | tr -c 'a-z0-9' '_')"
    # shellcheck disable=SC2086 # the line is word-split on purpose
    DARTQ_FLUTTER="$base/bin/flutter" DARTQ_DART="$base/bin/dart" face_run "$id" "$pkg" "$face" $line
    assert_eq "$DQ_RC" "3" "$face test $line: the tool's exit code"
    assert_eq "$(cat "$log")" "test $line" "$face test $line: the tool got the line verbatim"
    assert_contains "$(err_of "$id")" "dartq: delegating to" "$face test $line: one delegation line"
    assert_contains "$(err_of "$id")" "— $reason" "$face test $line: the reason"
  done
  # Non-`test` lines stay with the face, untouched.
  for face in fvm-dart dart-shim; do
    : >"$log"
    local cmd=("$DARTQ" fvm dart)
    [ "$face" = dart-shim ] && cmd=("$E2E_WORK/faces-shims/dart")
    ( cd "$pkg" && DARTQ_DART="$base/bin/dart" "${cmd[@]}" run tool/x.dart ) \
      >"$EVIDENCE/faces-run-$face.out" 2>"$EVIDENCE/faces-run-$face.err"
    assert_eq "$(cat "$log")" "run tool/x.dart" "$face run: passes through"
    assert_not_contains "$(err_of "faces-run-$face")" "delegating" "$face run: never the engine"
  done

  # --- 17.2 the engine: stock bytes, exit codes, --stats, replay ---------
  leg_begin test-faces-engine "each face's test line is dartq test: stock stdout and exit code, then a replay"
  if [ ! -x "$DARTQ_DART_SDK/bin/dart" ]; then
    skip "real Dart SDK not found at $DARTQ_DART_SDK (set DARTQ_DART_SDK)"
    return
  fi
  local dart="$DARTQ_DART_SDK/bin/dart"
  local flutter="${DARTQ_DART_SDK%/bin/cache/dart-sdk}/bin/flutter"
  local dpkg="$base/dart_pkg" fpkg="$base/flutter_pkg"
  # -p keeps the mtimes: a pubspec newer than its resolution would make
  # every runner (stock and dartq alike) resolve again first.
  cp -Rp "$REPO_ROOT/tests/testface/dart_pkg" "$dpkg"
  local suite
  for suite in pass_test fail_test; do
    DARTQ_DART="$dart" oracle_run "faces-dart-oracle-$suite" "$dpkg" "$dart" test -r failures-only "test/$suite.dart"
    local want_rc=$DQ_RC
    for face in test fvm-dart dart-shim; do
      local id="faces-dart-$face-$suite"
      DARTQ_DART="$dart" face_run "$id" "$dpkg" "$face" -r failures-only --stats "test/$suite.dart"
      assert_eq "$DQ_RC" "$want_rc" "$face test $suite: the stock exit code"
      if cmp -s "$EVIDENCE/faces-dart-oracle-$suite.out" "$EVIDENCE/$id.out"; then
        ok "$face test $suite: the stock stdout, byte for byte"
      else
        bad "$face test $suite: the stock stdout" "see $EVIDENCE/$id.out"
      fi
      assert_contains "$(err_of "$id")" "dartq test: 1 suites —" "$face test $suite: the engine ran it"
    done
  done
  for face in fvm-dart dart-shim; do
    DARTQ_DART="$dart" face_run "faces-dart-$face-rerun" "$dpkg" "$face" -r failures-only --stats test/pass_test.dart
    assert_contains "$(err_of "faces-dart-$face-rerun")" "1 replayed" "$face test: a rerun replays"
  done

  if [ ! -x "$flutter" ]; then
    skip "flutter not found beside $DARTQ_DART_SDK"
    return
  fi
  cp -Rp "$REPO_ROOT/tests/testface/flutter_pkg" "$fpkg"
  # The first `flutter test` of a package resolves it (its pub get prints
  # to stdout), and the flutter tool prints its update banner on the first
  # run of a day: this run takes both, so the byte-for-byte comparisons
  # below never see them.
  ( cd "$fpkg" && "$flutter" pub get ) >/dev/null 2>&1
  for suite in widget_test fail_widget_test; do
    oracle_run "faces-flutter-oracle-$suite" "$fpkg" "$flutter" test -r failures-only "test/$suite.dart"
    local want_rc=$DQ_RC
    for face in flutter fvm-flutter flutter-shim; do
      local id="faces-flutter-$face-$suite"
      DARTQ_FLUTTER="$flutter" face_run "$id" "$fpkg" "$face" -r failures-only --stats "test/$suite.dart"
      assert_eq "$DQ_RC" "$want_rc" "$face test $suite: the stock exit code"
      if cmp -s "$EVIDENCE/faces-flutter-oracle-$suite.out" "$EVIDENCE/$id.out"; then
        ok "$face test $suite: the stock stdout, byte for byte"
      else
        bad "$face test $suite: the stock stdout" "see $EVIDENCE/$id.out"
      fi
      assert_contains "$(err_of "$id")" "dartq test: 1 suites —" "$face test $suite: the engine ran it"
    done
  done
  for face in flutter fvm-flutter flutter-shim; do
    DARTQ_FLUTTER="$flutter" face_run "faces-flutter-$face-rerun" "$fpkg" "$face" -r failures-only --stats test/widget_test.dart
    assert_contains "$(err_of "faces-flutter-$face-rerun")" "1 replayed" "$face test: a rerun replays"
  done
}
