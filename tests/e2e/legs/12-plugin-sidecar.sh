# legs/12-plugin-sidecar.sh — the official analyze path's plugin sidecar
# (M1): over a workspace whose root options configure a local path
# plugin, `dartq analyze` (main server under the options overlay, the
# plugin in the dartq-hosted PluginServer) reports the diagnostic set
# `dart analyze` reports — cold, after an edit, after a file is added,
# after one is deleted and after the plugin's own source changed (the
# host rebuilds under its new key) — and the switch's off arm reports it
# too, through the main server's own plugin.
#
# Needs the real Dart SDK on a verified line (3.12.x) and
# analysis_server_plugin 0.3.14 in the pub cache (`dart pub get --offline`
# resolves the fixture); otherwise SKIP.

# The (severity, code, file, line, column, message) set of one
# `--format json` stdout, deduplicated, one row per line.
sidecar_rows() {
  python3 - "$1" <<'PYEOF'
import json, sys
text = open(sys.argv[1]).read()
start = text.find("{")
doc = json.loads(text[start:]) if start >= 0 else {"diagnostics": []}
rows = set()
for d in doc.get("diagnostics", []):
    loc = d["location"]
    start = loc["range"]["start"]
    rows.add((d["severity"], d["code"], loc["file"], start["line"], start["column"], d["problemMessage"]))
for row in sorted(rows):
    print("|".join(map(str, row)))
PYEOF
}

# sidecar_same ID_ORACLE ID_DARTQ DESCRIPTION — the two runs' row sets
# are equal and non-empty.
sidecar_same() {
  local oracle dartq
  oracle="$(sidecar_rows "$EVIDENCE/$1.out")"
  dartq="$(sidecar_rows "$EVIDENCE/$2.out")"
  if [ -n "$oracle" ] && [ "$oracle" = "$dartq" ]; then
    ok "$3"
  else
    bad "$3" "oracle: $(printf '%s' "$oracle" | tr '\n' ';') dartq: $(printf '%s' "$dartq" | tr '\n' ';')"
  fi
}

legs_12_run() {
  leg_begin plugin-sidecar "analyze: the plugin sidecar answers dart analyze's set (cold, edit, add, delete, plugin edit, off, failed build)"
  local dart="$DARTQ_DART_SDK/bin/dart"
  if [ ! -x "$dart" ]; then
    skip "real Dart SDK not found at $DARTQ_DART_SDK (set DARTQ_DART_SDK)"
    return
  fi
  case "$(head -1 "$DARTQ_DART_SDK/version")" in
    3.12.*) ;;
    *)
      skip "Dart $(head -1 "$DARTQ_DART_SDK/version") is not the verified 3.12 line"
      return
      ;;
  esac
  local ws="$E2E_WORK/sidecar"
  wf "$ws/pubspec.yaml" 'name: sidecar_ws
environment:
  sdk: ^3.12.0
'
  wf "$ws/analysis_options.yaml" 'plugins:
  probe_lints:
    path: tools/probe_lints
    diagnostics:
      no_foo: warning
'
  wf "$ws/tools/probe_lints/pubspec.yaml" 'name: probe_lints
environment:
  sdk: ^3.12.0
dependencies:
  analysis_server_plugin: ^0.3.14
  analyzer: ^12.1.0
'
  wf "$ws/tools/probe_lints/lib/main.dart" "import 'package:analysis_server_plugin/plugin.dart';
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
  String get name => 'probe_lints';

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
    if (node.name.lexeme.startsWith('foo')) {
      rule.reportAtToken(node.name);
    }
  }
}
"
  wf "$ws/lib/a.dart" 'var foo = 1;
int unused() => missing;
'
  wf "$ws/lib/b.dart" "import 'c.dart';
var bar = cValue;
"
  if ! ( cd "$ws" && "$dart" pub get --offline ) >"$EVIDENCE/sc-pubget.log" 2>&1; then
    skip "the fixture does not resolve offline (see sc-pubget.log)"
    return
  fi
  local -a env_dart=(env "DARTQ_DART=$dart")
  oracle() { ( cd "$ws" && "$dart" analyze --format=json . ) >"$EVIDENCE/$1.out" 2>"$EVIDENCE/$1.err"; }
  dq() {
    local id="$1"; shift
    ( cd "$ws" && "$@" "$DARTQ" analyze --stats --format json . ) >"$EVIDENCE/$id.out" 2>"$EVIDENCE/$id.err"
  }

  oracle sc-oracle-cold
  dq sc-cold "${env_dart[@]}"
  assert_contains "$(err_of sc-cold)" "plugin sidecar on" "--stats names the sidecar"
  sidecar_same sc-oracle-cold sc-cold "cold: the same set as dart analyze"
  assert_contains "$(cat "$EVIDENCE/sc-cold.out")" "no_foo" "the plugin's diagnostic is in it"

  dq sc-rerun "${env_dart[@]}"
  sidecar_same sc-oracle-cold sc-rerun "unchanged re-run: the same set"

  wf "$ws/lib/a.dart" 'var foo = 1;
var foo2 = 2;
'
  oracle sc-oracle-edit
  dq sc-edit "${env_dart[@]}"
  sidecar_same sc-oracle-edit sc-edit "edit: the same set"

  # A new file an existing import already names: the importer's
  # diagnostics move without the importer changing.
  wf "$ws/lib/c.dart" 'var cValue = 1;
var fooC = 3;
'
  oracle sc-oracle-add
  dq sc-add "${env_dart[@]}"
  sidecar_same sc-oracle-add sc-add "add: the same set"

  rm "$ws/lib/c.dart"
  oracle sc-oracle-del
  dq sc-del "${env_dart[@]}"
  sidecar_same sc-oracle-del sc-del "delete: the same set"

  # A plugin source edit: the live host's key moves, so it is rebuilt and
  # re-runs the whole analysis (its rule's message changes) while the
  # main server keeps serving.
  perl -pi -e 's/Do not name a variable foo\./Never name a variable foo./' \
    "$ws/tools/probe_lints/lib/main.dart"
  oracle sc-oracle-plugin
  dq sc-plugin "${env_dart[@]}"
  sidecar_same sc-oracle-plugin sc-plugin "plugin source edit: the same set"
  assert_contains "$(cat "$EVIDENCE/sc-plugin.out")" "Never name a variable foo" \
    "the rebuilt host reports the edited rule"

  # The hosts are a cache face of their own.
  "$DARTQ" cache stats >"$EVIDENCE/sc-cache.out" 2>&1
  assert_contains "$(cat "$EVIDENCE/sc-cache.out")" '"face":"plugin-host"' \
    "cache stats counts the plugin hosts"

  dq sc-off "${env_dart[@]}" DARTQ_PLUGIN_SIDECAR=0
  assert_contains "$(err_of sc-off)" "plugin sidecar off" "the off switch says so"
  sidecar_same sc-oracle-plugin sc-off "off: the main server's plugins, the same set"

  # A plugin that does not build: the host build fails (its marker spares
  # the next run the attempt), the server runs its own plugins, and the
  # answer is still dart analyze's.
  wf "$ws/tools/probe_lints/lib/main.dart" 'this is not dart
'
  oracle sc-oracle-broken
  dq sc-broken "${env_dart[@]}"
  if ls "$XDG_CACHE_HOME"/dartq/plugin-host/*.failed >/dev/null 2>&1; then
    ok "the failed build is recorded"
  else
    bad "the failed build is recorded" "no <key>.failed marker"
  fi
  sidecar_same sc-oracle-broken sc-broken "a failed host build falls back to the same set"

  # The resident daemons (and their server and host children, one
  # process group each) go before the zero-orphan sweep.
  local state
  for state in "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/state.json; do
    [ -f "$state" ] && kill "$(cat "$state")" 2>/dev/null
  done
  sleep 1
}
