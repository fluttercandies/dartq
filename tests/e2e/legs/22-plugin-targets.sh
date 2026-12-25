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
  ( cd "$ws" && "$DARTQ" analyze --format json "$@" ) \
    >"$EVIDENCE/r22-$id.out" 2>"$EVIDENCE/r22-$id.err" || rc=$?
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
  if ! ( cd "$ws" && "$dart" pub get --offline ) >"$EVIDENCE/r22-pubget.log" 2>&1; then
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
  if history_has 'BUG'; then
    bad "no early answer differed and no diff went missing" "$(history_events | grep BUG | tail -3)"
  else
    ok "no early answer differed and no diff went missing"
  fi
  history_events >"$EVIDENCE/r22-events.log"
  history_stop
  unset DARTQ_DART DARTQ_IDE DARTQ_LIBRARY_CACHE DARTQ_ANSWER_RECORD DARTQ_PLUGIN_SIDECAR
}
