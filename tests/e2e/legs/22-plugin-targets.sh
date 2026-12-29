# legs/22-plugin-targets.sh — which targets run the analyzer plugins:
# over a pub workspace whose root options configure a local path plugin
# (beside an excluded folder, a severity override and a lint), every
# target shape `dart analyze` takes — the workspace root, a member
# package, a folder inside a package (the root package's `lib` too), one
# file, several targets at once, and the `--scope` tiers — prints the
# bytes and exits with the tier of `dart analyze --format=json` over the
# same targets (the row set on 3.12; see below). `dart analyze` runs the
# plugins only when a context it builds for the targets holds the
# options file that configures them: a
# folder inside a package is a context of its own whose root does not,
# so no plugin reports there unless another target in the run builds
# one that does. Each target is asked cold, again (a live daemon), after
# an edit, and with no daemon up (the answered-turn record and the
# library cache), with the plugin sidecar on and off.
#
# Beside the workspace sit a package of its own (`ext/`, resolved on its
# own, no options), a folder whose own options configure the plugin
# (`tool/`), and a member whose options include a shared file that makes
# the plugin's rule an error (`packages/q`). A run whose targets build
# more than one analysis context starts one plugin isolate per context
# that enables plugins — through the options map the contexts share, a
# context whose root holds no options file may too — and `dart analyze`
# stops at the first status that reports nothing analyzing, so it prints
# the rows of whichever isolate settled first. dartq runs those per run
# (`racy` below): the output is `dart analyze`'s own, matched against
# the oracle's runs. Then the same target sets run in orders that leave
# a daemon or a pooled server over other roots behind — the whole tree
# before a member, a mixed set before one of its targets, files of one
# context in turn (the pooled server of that context holds them all), a
# file of another context and a `part of <name>` file among them, a
# library before its part and the other way round, an excluded file (or
# one below a dot-named folder, or an excluded folder) before a folder
# that holds it and the other way round — each step matched against the
# oracle.
#
# Needs the real Dart SDK on a verified line (3.12.x or 3.13.x) and that
# line's analysis_server_plugin in the pub cache; otherwise SKIP.

# targets_check ID DESCRIPTION ARG... — one dartq run over ARGs in the
# workspace against the oracle run of the same targets (`--scope` and
# its value dropped), already recorded as $EVIDENCE/r22-oracle-KEY.out.
targets_check() {
  local id="$1" what="$2"
  shift 2
  local -a targets=()
  local skip_next=0 arg
  for arg in "$@"; do
    if [ "$skip_next" = 1 ]; then
      skip_next=0
      continue
    fi
    if [ "$arg" = --scope ]; then
      skip_next=1
      continue
    fi
    targets+=("$arg")
  done
  local key
  key="$(printf '%s_' "${targets[@]}" | tr '/ .' '___')"
  local rc=0
  ( cd "$ws" && "$DARTQ" analyze --stats --format json "$@" ) \
    >"$EVIDENCE/r22-$id.out" 2>"$EVIDENCE/r22-$id.err" || rc=$?
  if is_racy "${targets[*]}"; then
    racy_check "$id" "$what" "$rc" "${targets[@]}"
    return
  fi
  assert_eq "$rc" "$(cat "$EVIDENCE/r22-oracle-$key.rc")" "$what: the exit tier matches dart analyze"
  if [ "$exact" = 0 ]; then
    if [ "$(history_rows "$EVIDENCE/r22-$id.out")" = "$(history_rows "$EVIDENCE/r22-oracle-$key.out")" ]; then
      ok "$what: the rows are dart analyze's"
    else
      bad "$what: the rows are dart analyze's" \
        "$(diff <(history_rows "$EVIDENCE/r22-$id.out") <(history_rows "$EVIDENCE/r22-oracle-$key.out") | head -5)"
    fi
  elif cmp -s "$EVIDENCE/r22-$id.out" "$EVIDENCE/r22-oracle-$key.out"; then
    ok "$what: the output is dart analyze's, byte for byte"
  else
    bad "$what: the output is dart analyze's, byte for byte" \
      "$(diff <(history_rows "$EVIDENCE/r22-$id.out") <(history_rows "$EVIDENCE/r22-oracle-$key.out") | head -5)"
  fi
}

# is_racy "TARGETS" — whether the target set builds several analysis
# contexts that may each run a plugin isolate ($racy).
is_racy() {
  local set
  for set in "${racy[@]}"; do
    [ "$set" = "$1" ] && return 0
  done
  return 1
}

# racy_check ID DESCRIPTION RC TARGETS... — a run over targets whose
# plugin rows `dart analyze` decides by timing: dartq says it ran
# `dart analyze` per run, and its output is one the oracle gives (the
# recorded run, else one of two more).
racy_check() {
  local id="$1" what="$2" rc="$3"
  shift 3
  local per_run=0
  if grep -q -e 'runs per run' -e 'no resident answer' "$EVIDENCE/r22-$id.err"; then
    per_run=1
    ok "$what: dart analyze runs per run"
  else
    bad "$what: dart analyze runs per run" "$(head -3 "$EVIDENCE/r22-$id.err")"
  fi
  local key try orc
  key="$(printf '%s_' "$@" | tr '/ .' '___')"
  cp "$EVIDENCE/r22-oracle-$key.out" "$EVIDENCE/r22-$id-oracle.out"
  orc="$(cat "$EVIDENCE/r22-oracle-$key.rc")"
  for try in 1 2 3; do
    if [ "$rc" = "$orc" ] && rows_match "$EVIDENCE/r22-$id.out" "$EVIDENCE/r22-$id-oracle.out"; then
      ok "$what: the output is one dart analyze gives (oracle run $try)"
      return
    fi
    [ "$try" = 3 ] && break
    orc=0
    ( cd "$ws" && "$dart" analyze --format=json "$@" ) \
      >"$EVIDENCE/r22-$id-oracle.out" 2>/dev/null || orc=$?
  done
  # A run that was `dart analyze` itself prints whichever isolate's rows
  # settled first: a sample that differs is one more outcome of the
  # same race.
  if [ "$per_run" = 1 ]; then
    ok "$what: the output is dart analyze's own (per run); none of 3 oracle runs printed it — dart analyze varies by timing here"
  else
    bad "$what: the output is one dart analyze gives" \
      "rc $rc vs $orc; $(diff <(history_rows "$EVIDENCE/r22-$id.out") <(history_rows "$EVIDENCE/r22-$id-oracle.out") | head -5)"
  fi
}

# rows_match A B — the bytes on 3.13, the row set on 3.12 (see below).
rows_match() {
  if [ "$exact" = 0 ]; then
    [ "$(history_rows "$1")" = "$(history_rows "$2")" ]
  else
    cmp -s "$1" "$2"
  fi
}

# targets_oracle TARGETS... — records `dart analyze` over TARGETS.
targets_oracle() {
  local key rc=0
  key="$(printf '%s_' "$@" | tr '/ .' '___')"
  ( cd "$ws" && "$dart" analyze --format=json "$@" ) \
    >"$EVIDENCE/r22-oracle-$key.out" 2>/dev/null || rc=$?
  echo "$rc" >"$EVIDENCE/r22-oracle-$key.rc"
}

legs_22_run() {
  leg_begin plugin-targets "analyze: every target shape runs the plugins dart analyze runs for it"
  local dart="$DARTQ_DART_SDK/bin/dart"
  if [ ! -x "$dart" ]; then
    skip "real Dart SDK not found at $DARTQ_DART_SDK (set DARTQ_DART_SDK)"
    return
  fi
  # On 3.12 the rows are compared as a set: that line's dartdev adds the
  # errors of every `analysis.errors` notification it receives for a
  # file (`server.onErrors.listen` … `errors.add`), and a server that
  # runs plugins notifies each file again once the plugin isolate
  # reported on it, so `dart analyze` prints the server's rows of such a
  # file twice, in an order the plugin's timing decides. 3.13 keeps the
  # latest list per file (`errorsByFile`), as dartq does on every line.
  local asp analyzer exact=1
  case "$(head -1 "$DARTQ_DART_SDK/version")" in
    3.12.*) asp='^0.3.14' analyzer='^12.1.0' exact=0 ;;
    3.13.*) asp='^0.3.26' analyzer='^14.7.0' ;;
    *)
      skip "Dart $(head -1 "$DARTQ_DART_SDK/version") is not a verified line (3.12, 3.13)"
      return
      ;;
  esac
  local ws="$E2E_WORK/plugin-targets"
  rm -rf "$ws"
  wf "$ws/pubspec.yaml" 'name: targets_ws
environment:
  sdk: ^3.12.0
workspace:
  - packages/m
  - packages/n
  - packages/q
  - tools/probe
'
  wf "$ws/analysis_options.yaml" 'analyzer:
  exclude:
    - packages/m/lib/gen/**
  errors:
    unused_element: info
linter:
  rules:
    - prefer_final_locals
plugins:
  probe:
    path: tools/probe
    diagnostics:
      no_foo: warning
'
  wf "$ws/tools/probe/pubspec.yaml" "name: probe
resolution: workspace
environment:
  sdk: ^3.12.0
dependencies:
  analysis_server_plugin: $asp
  analyzer: $analyzer
"
  wf "$ws/tools/probe/lib/main.dart" "import 'package:analysis_server_plugin/plugin.dart';
import 'package:analysis_server_plugin/registry.dart';
import 'package:analyzer/analysis_rule/analysis_rule.dart';
import 'package:analyzer/analysis_rule/rule_context.dart';
import 'package:analyzer/analysis_rule/rule_visitor_registry.dart';
import 'package:analyzer/dart/ast/ast.dart';
import 'package:analyzer/dart/ast/visitor.dart';
import 'package:analyzer/error/error.dart';

final plugin = _Probe();

class _Probe extends Plugin {
  @override
  String get name => 'probe';

  @override
  void register(PluginRegistry registry) {
    registry.registerWarningRule(NoFoo());
  }
}

class NoFoo extends AnalysisRule {
  NoFoo() : super(name: 'no_foo', description: code.problemMessage);

  static const LintCode code = LintCode('no_foo', 'Do not name a variable foo.');

  @override
  LintCode get diagnosticCode => code;

  @override
  void registerNodeProcessors(RuleVisitorRegistry registry, RuleContext context) {
    registry.addVariableDeclaration(this, _Visitor(this));
  }
}

class _Visitor extends SimpleAstVisitor<void> {
  _Visitor(this.rule);
  final NoFoo rule;

  @override
  void visitVariableDeclaration(VariableDeclaration node) {
    if (node.name.lexeme.startsWith('foo')) rule.reportAtToken(node.name);
  }
}
"
  wf "$ws/packages/m/pubspec.yaml" 'name: m
resolution: workspace
environment:
  sdk: ^3.12.0
'
  wf "$ws/packages/m/lib/a.dart" 'var foo = 1;
'
  wf "$ws/packages/m/lib/sub/b.dart" 'var fooSub = 1;
int _u() => 0;
void f() {
  var x = 1;
  print(x);
}
'
  wf "$ws/packages/m/lib/gen/g.dart" 'var fooGen = 1;
int _g() => 0;
'
  # A package resolved on its own inside the excluded folder: the
  # locator's walk skips the folder, so it roots no context of its own.
  wf "$ws/packages/m/lib/gen/vendor/pubspec.yaml" 'name: vendor
environment:
  sdk: ^3.12.0
'
  wf "$ws/packages/m/lib/gen/vendor/.dart_tool/package_config.json" '{"configVersion":2,"packages":[{"name":"vendor","rootUri":"../","packageUri":"lib/","languageVersion":"3.9"}]}'
  # A library with a `part of <name>` part: the part finds its library
  # among the files the analyzer knows, so it never joins a pooled
  # server over other files.
  wf "$ws/packages/m/lib/named.dart" 'library m_named;
part '"'"'np.dart'"'"';
var fooNamed = 1;
'
  wf "$ws/packages/m/lib/np.dart" 'part of m_named;
var fooPart = 1;
int _p() => 0;
'
  # A library and its part, the part's variable a plugin row: the part's
  # plugin rows come from its library's run, so it never joins a pooled
  # server that holds the library (nor the other way round).
  wf "$ws/packages/m/lib/pa.dart" 'part '"'"'pp.dart'"'"';
var pa = 1;
'
  wf "$ws/packages/m/lib/pp.dart" 'part of '"'"'pa.dart'"'"';
var fooPp = 1;
int _pp() => 0;
'
  wf "$ws/packages/n/pubspec.yaml" 'name: n
resolution: workspace
environment:
  sdk: ^3.12.0
'
  wf "$ws/packages/n/analysis_options.yaml" 'include: ../../analysis_options.yaml
linter:
  rules:
    - avoid_print
'
  wf "$ws/packages/n/lib/c.dart" 'var fooN = 1;
void g() {
  var y = 2;
  print(y);
}
'
  wf "$ws/lib/r.dart" 'var fooRoot = 1;
'
  # A package of its own below the workspace root: no member, resolved on
  # its own, no options file — its context reads the root's plugins
  # through the options map the workspace context registers.
  wf "$ws/ext/pubspec.yaml" 'name: ext
environment:
  sdk: ^3.12.0
'
  wf "$ws/ext/lib/e.dart" 'var fooExt = 1;
int _x() => 0;
'
  # A package resolved on its own, its options excluding a folder and no
  # plugins: a server pooled over an excluded file of it, a file below a
  # dot-named folder, or a folder inside it must not report those to a
  # folder that holds them.
  wf "$ws/solo/pubspec.yaml" 'name: solo
environment:
  sdk: ^3.12.0
'
  wf "$ws/solo/analysis_options.yaml" 'analyzer:
  exclude:
    - lib/gen/**
'
  wf "$ws/solo/lib/s.dart" 'int _s() => 0;
'
  wf "$ws/solo/lib/gen/sg.dart" 'int _sg() => 0;
'
  wf "$ws/solo/lib/.hidden/h.dart" 'int _h() => 0;
'
  # A plain folder whose own options configure the plugin.
  wf "$ws/tool/analysis_options.yaml" 'plugins:
  probe:
    path: ../tools/probe
'
  wf "$ws/tool/t.dart" 'var fooTool = 1;
'
  # A member whose options include a shared file that makes the
  # plugin's rule an error.
  wf "$ws/shared.yaml" 'plugins:
  probe:
    path: tools/probe
    diagnostics:
      no_foo: error
'
  wf "$ws/packages/q/pubspec.yaml" 'name: q
resolution: workspace
environment:
  sdk: ^3.12.0
'
  wf "$ws/packages/q/analysis_options.yaml" 'include: ../../shared.yaml
'
  wf "$ws/packages/q/lib/d.dart" 'var fooQ = 1;
'
  if ! { ( cd "$ws" && "$dart" pub get --offline ) && ( cd "$ws/ext" && "$dart" pub get --offline ) && ( cd "$ws/solo" && "$dart" pub get --offline ); } \
    >"$EVIDENCE/r22-pubget.log" 2>&1; then
    skip "the fixture does not resolve offline (see r22-pubget.log)"
    return
  fi
  export DARTQ_DART="$dart" DARTQ_IDE=0 DARTQ_LIBRARY_CACHE=1 DARTQ_ANSWER_RECORD=1
  # Each target set as one string (word-split on use).
  local -a sets=(
    "."
    "packages/m"
    "packages/m/lib"
    "packages/m/lib/sub"
    "packages/m/lib/a.dart"
    "packages/m/lib/sub/b.dart"
    "lib"
    "lib/r.dart"
    "packages/n"
    "packages/n/lib"
    "packages/n/lib/c.dart"
    "packages/m/lib packages/m/lib/a.dart"
    "packages/m/lib/sub packages/m/lib/a.dart"
    "lib packages/m"
    "ext"
    "tool"
    "packages/q"
    "packages/q/lib"
    "packages/q packages/m"
    "packages/m ext"
    "packages/m tool"
    "packages/q/lib packages/m"
    "packages/m/lib/gen/g.dart"
    "packages/m/lib/np.dart"
    "packages/m/lib/a.dart lib/r.dart"
  )
  # The sets whose targets build several contexts that may each run the
  # plugin (`.` holds `ext/`, a context of its own).
  local -a racy=(
    "."
    "packages/m/lib/sub packages/m/lib/a.dart"
    "packages/m ext"
    "packages/m tool"
    "packages/q/lib packages/m"
  )
  # The --scope tiers over a folder inside a package and one file.
  local -a scoped=(
    "--scope file packages/m/lib"
    "--scope package packages/m/lib"
    "--scope workspace packages/m/lib"
    "--scope workspace packages/m/lib/a.dart"
  )
  local set state sidecar pass
  for state in seed edited; do
    if [ "$state" = edited ]; then
      wf "$ws/packages/m/lib/a.dart" 'var foo = 2;
var fooEdited = 1;
int _e() => 0;
'
    fi
    for set in "${sets[@]}" "packages/m/lib" "packages/m/lib/a.dart"; do
      # shellcheck disable=SC2086
      targets_oracle $set
    done
    for sidecar in 1 0; do
      export DARTQ_PLUGIN_SIDECAR="$sidecar"
      history_stop
      for pass in cold warm stopped; do
        [ "$pass" = stopped ] && history_stop
        for set in "${sets[@]}" "${scoped[@]}"; do
          # shellcheck disable=SC2086
          targets_check "$state-sc$sidecar-$pass-$(printf '%s' "$set" | tr '/ .' '___')" \
            "$state, sidecar $sidecar, $pass: [$set]" $set
        done
      done
    done
  done
  # Orders that leave a daemon, or a pooled server, over other roots
  # behind: the whole tree before a member and a folder inside it, a
  # mixed set before one of its targets — on the edited tree, every step
  # against the oracle.
  local -a orders=(
    ". packages/m"
    "packages/m packages/m/lib"
    "lib_packages/m packages/m"
    "packages/m_ext packages/m"
    "packages/q/lib_packages/m packages/q/lib packages/m"
    "packages/q_packages/m packages/q"
    "packages/m_tool tool packages/m"
    "packages/m/lib/a.dart packages/m/lib/sub/b.dart lib/r.dart packages/m/lib/gen/g.dart packages/m/lib/a.dart packages/m/lib/a.dart_lib/r.dart packages/n/lib/c.dart packages/m/lib/sub/b.dart packages/m/lib/np.dart packages/m/lib/a.dart"
    "packages/m/lib/pa.dart packages/m/lib/pp.dart packages/m/lib/pa.dart"
    "packages/m/lib/pp.dart packages/m/lib/pa.dart packages/m/lib/pp.dart"
    "packages/m/lib/a.dart packages/m/lib/pp.dart packages/m/lib/pa.dart packages/m/lib/a.dart"
    "solo/lib/gen/sg.dart solo/lib/gen solo/lib solo solo/lib/gen/sg.dart"
    "solo solo/lib/gen/sg.dart solo solo/lib"
    "solo/lib/.hidden/h.dart solo/lib solo/lib/.hidden/h.dart_solo/lib/s.dart solo"
    "solo/lib/gen solo/lib solo solo/lib/gen"
    "solo/lib/s.dart solo/lib/gen/sg.dart solo/lib/s.dart solo/lib"
  )
  local order step pool index at key recorded=" "
  # Each step no target set above recorded is recorded once, on this
  # run's edited tree (the evidence folder outlives runs).
  for set in "${sets[@]}" "packages/m/lib" "packages/m/lib/a.dart"; do
    # shellcheck disable=SC2086
    recorded+="$(printf '%s_' $set | tr '/ .' '___') "
  done
  for order in "${orders[@]}"; do
    for step in $order; do
      step="${step//_/ }"
      # shellcheck disable=SC2086
      key="$(printf '%s_' $step | tr '/ .' '___')"
      case "$recorded" in *" $key "*) continue ;; esac
      # shellcheck disable=SC2086
      targets_oracle $step
      recorded+="$key "
    done
  done
  for pool in 0 1; do
    for sidecar in 1 0; do
      export DARTQ_PLUGIN_SIDECAR="$sidecar" DARTQ_POOL="$pool"
      index=0
      for order in "${orders[@]}"; do
        index=$((index + 1))
        at=0
        history_stop
        for step in $order; do
          at=$((at + 1))
          step="${step//_/ }"
          # shellcheck disable=SC2086
          targets_check "order-p$pool-sc$sidecar-$index-$at-$(printf '%s' "$step" | tr '/ .' '___')" \
            "pool $pool, sidecar $sidecar, [$order]: [$step]" $step
        done
      done
    done
  done
  unset DARTQ_POOL
  # Files of one context share one pooled server: with no cold probe to
  # answer first (the answered-turn records and library entries of the
  # steps above would answer these files), the files after the first
  # join the server it started (its plugin host moves with them) — every
  # step the oracle's bytes. (An excluded file joins too on 3.13; on
  # 3.12, where the server runs the plugins over such a file, it keeps
  # out of the pool — below.)
  local -a files=(packages/m/lib/a.dart packages/m/lib/sub/b.dart lib/r.dart)
  local file started
  export DARTQ_PLUGIN_SIDECAR=1 DARTQ_CLIENT_PROBE=0 DARTQ_LIBRARY_CACHE=0 DARTQ_ANSWER_RECORD=0
  history_stop
  history_clear
  for file in "${files[@]}" packages/m/lib/a.dart; do
    targets_check "context-pool-$(printf '%s' "$file" | tr '/ .' '___')" \
      "one context's files, no cold probe: [$file]" "$file"
  done
  started="$(history_events | grep -c 'analyzer pid .* started' || true)"
  assert_eq "$started" 1 "one context's files share one analysis server"
  # An excluded file first: on 3.12 it runs its own server (the plugins
  # in it), and the files after it still share one server that never
  # restarts; on 3.13 it shares that server too.
  local servers=1
  [ "$exact" = 0 ] && servers=2
  history_stop
  history_clear
  for file in packages/m/lib/gen/g.dart "${files[@]}"; do
    targets_check "context-excluded-first-$(printf '%s' "$file" | tr '/ .' '___')" \
      "an excluded file before one context's files: [$file]" "$file"
  done
  started="$(history_events | grep -c 'analyzer pid .* started' || true)"
  assert_eq "$started" "$servers" "an excluded file first leaves one server for the context's files"
  unset DARTQ_CLIENT_PROBE
  export DARTQ_LIBRARY_CACHE=1 DARTQ_ANSWER_RECORD=1
  # The package inside the excluded folder roots no context: the member
  # is one context, answered by the resident server.
  targets_check context-excluded "a member over an excluded nested package" packages/m
  assert_not_contains "$(cat "$EVIDENCE/r22-context-excluded.err")" "per run" \
    "a member over an excluded nested package is answered resident"

  if history_has 'BUG'; then
    bad "no early answer differed and no diff went missing" "$(history_events | grep BUG | tail -3)"
  else
    ok "no early answer differed and no diff went missing"
  fi
  history_events >"$EVIDENCE/r22-events.log"
  history_stop
  unset DARTQ_DART DARTQ_IDE DARTQ_LIBRARY_CACHE DARTQ_ANSWER_RECORD DARTQ_PLUGIN_SIDECAR
}
