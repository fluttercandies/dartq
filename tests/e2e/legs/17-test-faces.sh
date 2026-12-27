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
#     engine's `--stats` line, and a rerun replays from the result cache;
#   * real SDK: suites printing how their process was launched
#     (`Platform.executable`, `resolvedExecutable`, `script`,
#     `executableArguments`) print what they print under the stock runner,
#     grouped, stock and replayed alike.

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
  legs_17_faces
  legs_17_platform
}

legs_17_faces() {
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

# platform_suite FILE LABEL IMPORT LAUNCH — a suite printing its launch
# values, one `LABEL name=value` line each; LAUNCH=1 adds the launch reads
# (`Platform.script`, `Platform.executableArguments`). The stock runner
# names `Platform.script` after a fresh temp dir and its compile ordinal,
# which differ from one stock run to the next: those two segments print
# masked.
platform_suite() {
  local launch=""
  [ "$4" = 1 ] && launch="
    print('$2 script=\${Platform.script.toString().replaceAll(RegExp(r'dart_test\\.\\w+/kernel\\.\\w+/test\\.dart_\\d+'), '<kernel>')}');
    print('$2 executableArguments=\${Platform.executableArguments}');"
  wf "$1" "import 'dart:io';
import '$3';
void main() {
  test('$2', () {
    print('$2 executable=\${Platform.executable}');
    print('$2 resolvedExecutable=\${Platform.resolvedExecutable}');$launch
  });
}
"
}

# platform_lines ID — the launch lines of one run's stdout, sorted.
platform_lines() {
  grep -E '^[a-z0-9]+ (executable|resolvedExecutable|script|executableArguments)=' \
    "$EVIDENCE/$1.out" | sort
}

# platform_check ID ORACLE-ID WHAT — ID's launch lines equal the oracle's.
platform_check() {
  platform_lines "$2" >"$EVIDENCE/$2.platform"
  platform_lines "$1" >"$EVIDENCE/$1.platform"
  if [ ! -s "$EVIDENCE/$2.platform" ]; then
    bad "$3: the oracle printed no launch lines" "see $EVIDENCE/$2.out"
  elif cmp -s "$EVIDENCE/$2.platform" "$EVIDENCE/$1.platform"; then
    ok "$3: the stock launch values, byte for byte"
  else
    bad "$3: the stock launch values" "diff $EVIDENCE/$2.platform $EVIDENCE/$1.platform"
  fi
}

legs_17_platform() {
  leg_begin test-faces-platform "suites read the stock runner's Platform.executable, resolvedExecutable, script and executableArguments"
  if [ ! -x "$DARTQ_DART_SDK/bin/dart" ]; then
    skip "real Dart SDK not found at $DARTQ_DART_SDK (set DARTQ_DART_SDK)"
    return
  fi
  local base="$E2E_WORK/platform" dart="$DARTQ_DART_SDK/bin/dart"
  local flutter="${DARTQ_DART_SDK%/bin/cache/dart-sdk}/bin/flutter"
  local dpkg="$base/dart_pkg" fpkg="$base/flutter_pkg" n
  # Four suites that read no launch value run grouped; the fifth reads
  # `Platform.script` and runs under the stock loader. `dart` is run by
  # name, from PATH, as a shell runs it: the runner's argv[0] is `dart`.
  mkdir -p "$base"
  cp -Rp "$REPO_ROOT/tests/testface/dart_pkg" "$dpkg"
  rm -r "$dpkg/test"
  for n in 1 2 3 4; do
    platform_suite "$dpkg/test/p${n}_test.dart" "p$n" package:test/test.dart 0
  done
  platform_suite "$dpkg/test/launch_test.dart" launch package:test/test.dart 1
  local path="$(dirname "$dart"):$PATH"
  PATH="$path" oracle_run platform-dart-oracle "$dpkg" dart test -r expanded
  assert_eq "$DQ_RC" 0 "dart test: the probe suites pass"
  local run
  for run in cold warm; do
    PATH="$path" DARTQ_DART="$dart" face_run "platform-dart-$run" "$dpkg" test -r expanded --stats
    assert_eq "$DQ_RC" 0 "dartq test ($run): the stock exit code"
    platform_check "platform-dart-$run" platform-dart-oracle "dartq test ($run)"
  done
  assert_contains "$(err_of platform-dart-cold)" "0 replayed, 4 grouped, 1 stock" "dartq test (cold): grouped and stock both ran"
  assert_contains "$(err_of platform-dart-warm)" "5 replayed" "dartq test (warm): every suite replayed"

  if [ ! -x "$flutter" ]; then
    skip "flutter not found beside $DARTQ_DART_SDK"
    return
  fi
  cp -Rp "$REPO_ROOT/tests/testface/flutter_pkg" "$fpkg"
  rm -r "$fpkg/test"
  for n in 1 2 3 4; do
    platform_suite "$fpkg/test/p${n}_test.dart" "p$n" package:flutter_test/flutter_test.dart 0
  done
  platform_suite "$fpkg/test/launch_test.dart" launch package:flutter_test/flutter_test.dart 1
  ( cd "$fpkg" && "$flutter" pub get ) >/dev/null 2>&1
  oracle_run platform-flutter-oracle "$fpkg" "$flutter" test -r expanded
  assert_eq "$DQ_RC" 0 "flutter test: the probe suites pass"
  for run in cold warm; do
    DARTQ_FLUTTER="$flutter" face_run "platform-flutter-$run" "$fpkg" flutter -r expanded --stats
    assert_eq "$DQ_RC" 0 "dartq flutter test ($run): the stock exit code"
    platform_check "platform-flutter-$run" platform-flutter-oracle "dartq flutter test ($run)"
  done
  assert_contains "$(err_of platform-flutter-cold)" " grouped, 1 stock" "dartq flutter test (cold): the launch suite ran stock"
  assert_contains "$(err_of platform-flutter-warm)" "5 replayed" "dartq flutter test (warm): every suite replayed"
}
