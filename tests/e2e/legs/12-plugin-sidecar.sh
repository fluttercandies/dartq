# legs/12-plugin-sidecar.sh — the official analyze path's plugin sidecar
# (M1): over a workspace whose root options configure a local path
# plugin, `dartq analyze` (main server under the options overlay, the
# plugin in the dartq-hosted PluginServer) reports the diagnostic set
# `dart analyze` reports — cold, after an edit, after a file is added,
# after one is deleted, after a part file is added, after one round of
# mixed additions, deletions and edits, after a directory is deleted
# (all of those on the live servers, no restart), after a deletion of a
# file the server reads from disk (in place too), and after the
# plugin's own source changed (the host rebuilds under its new key) —
# and the switch's off arm reports it too, through the main server's own
# plugin — and over a pub workspace whose member package's options
# include the root options file (inheriting its plugins, one of them
# through a file of its own; the root's own options diagnostics reaching
# them), cold, after a member edit and after a member file is added, then
# with a member configuring plugins of its own (refused: the main
# server's plugins, an edit restarting it) and back. The host's per-library
# result cache serves a dead daemon's successor, and drops what a
# dependency's API change, an input file the plugin read (live host and
# dead daemon alike) or a plugin whose code reads the clock invalidates.
#
# Needs the real Dart SDK on a verified line (3.12.x or 3.13.x) and that
# line's analysis_server_plugin in the pub cache (`dart pub get --offline`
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

# sidecar_stop_daemons — kills the resident daemons (their server and
# host children go with them) and waits until they are gone.
sidecar_stop_daemons() {
  local state pid
  for state in "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/state.json; do
    [ -f "$state" ] || continue
    pid="$(cat "$state")"
    kill "$pid" 2>/dev/null
    for _ in $(seq 100); do
      kill -0 "$pid" 2>/dev/null || break
      sleep 0.1
    done
  done
}

# sidecar_served ID — the result cache's served count on one run's
# `--stats` line (0 when it names none).
# sidecar_events — the resident daemons' events logs.
sidecar_events() {
  cat "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/events.log 2>/dev/null
}

# await_sidecar_switch — waits for a daemon whose server ran the plugins
# while its host built to hand them to the host ("stopped
# (sidecar-ready)", then the host serving); 1 when that never happens.
await_sidecar_switch() {
  for _ in $(seq 1200); do
    if sidecar_events | grep -A100 'stopped (sidecar-ready)' | grep -q 'plugin host pid .* serving'; then
      return 0
    fi
    sleep 0.5
  done
  return 1
}

sidecar_served() {
  grep -o 'results: [0-9]* served' "$EVIDENCE/$1.err" | grep -o '[0-9][0-9]*' | tail -1 | grep . || echo 0
}

# sidecar_same ID_ORACLE ID_DARTQ DESCRIPTION — the two runs' row sets
# are equal and non-empty.
# sidecar_rebuilds — how many analyzer restarts for a tree change the
# resident daemons logged.
sidecar_rebuilds() {
  cat "$XDG_CACHE_HOME"/dartq/analyzer/daemons/*/events.log 2>/dev/null | grep -c "analyzer pid .* stopped (rebuild)"
}

# sidecar_kept DESCRIPTION — no analyzer restart for a tree change yet.
sidecar_kept() {
  local now
  now="$(sidecar_rebuilds)"
  if [ "$now" = 0 ]; then
    ok "$1"
  else
    bad "$1" "analyzer restarts: $now"
  fi
}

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

# sidecar_switch PREFIX STATE_A STATE_B — with the library cache on, a
# live daemon over lib/a.dart switched to STATE_B and back to STATE_A
# twice after a seed run: every run reports dart analyze's set. Prints
# nothing; the events of the switches back are left in the log.
sidecar_switch() {
  local prefix="$1" state_a="$2" state_b="$3" round
  sidecar_stop_daemons
  wf "$ws/lib/a.dart" "$state_a"
  history_clear
  dq "$prefix-seed" "${env_lib[@]}"
  early_settled || true
  wf "$ws/lib/a.dart" "$state_b"
  history_clear
  dq "$prefix-b0" "${env_lib[@]}"
  early_settled || true
  : >"$EVIDENCE/$prefix-events.log"
  for round in 1 2; do
    wf "$ws/lib/a.dart" "$state_a"
    history_clear
    oracle "$prefix-oracle-a$round"
    dq "$prefix-a$round" "${env_lib[@]}"
    sidecar_same "$prefix-oracle-a$round" "$prefix-a$round" "$prefix: back to the first state ($round): the same set"
    early_settled || true
    history_events >>"$EVIDENCE/$prefix-events.log"
    wf "$ws/lib/a.dart" "$state_b"
    history_clear
    oracle "$prefix-oracle-b$round"
    dq "$prefix-b$round" "${env_lib[@]}"
    sidecar_same "$prefix-oracle-b$round" "$prefix-b$round" "$prefix: back to the edited state ($round): the same set"
    early_settled || true
    history_events >>"$EVIDENCE/$prefix-events.log"
  done
  wf "$ws/lib/a.dart" "$state_a"
}

# sidecar_cold PREFIX HIT — with no daemon up, an answered-turn record
# and then the library cache, each seeded by one run: the next run
# reports dart analyze's set and, with HIT 1, answers without a server;
# with HIT 0 it starts one, the probe saying why it replayed nothing.
sidecar_cold() {
  local prefix="$1" hit="$2" cache pattern
  for cache in record library; do
    local -a env_cache
    if [ "$cache" = record ]; then
      env_cache=(env "DARTQ_DART=$dart" DARTQ_LIBRARY_CACHE=0 DARTQ_ANSWER_RECORD=1)
      pattern='answer record hit'
    else
      env_cache=(env "DARTQ_DART=$dart" DARTQ_LIBRARY_CACHE=1 DARTQ_ANSWER_RECORD=0)
      pattern='library cache hit'
    fi
    sidecar_stop_daemons
    history_clear
    dq "$prefix-$cache-seed" "${env_cache[@]}"
    [ "$hit" = 1 ] && { pinned_wait_saved || true; }
    sidecar_stop_daemons
    history_clear
    oracle "$prefix-$cache-oracle"
    dq "$prefix-$cache" "${env_cache[@]}"
    sidecar_same "$prefix-$cache-oracle" "$prefix-$cache" "$prefix: a daemon-less $cache run: the same set"
    if [ "$hit" = 1 ]; then
      pinned_served "$prefix-$cache" "$prefix: a $cache over an unchanged tree" "$pattern"
    elif history_has "$pattern"; then
      bad "$prefix: a $cache never replays the host's rows" "$(history_events | grep -- "$pattern" | tail -1)"
    elif history_has 'answer record and library cache skipped (the plugin host reads inputs it cannot record)' &&
      history_has 'analyzer pid .* started'; then
      ok "$prefix: a $cache never replays the host's rows"
    else
      bad "$prefix: a $cache never replays the host's rows" "$(history_events | tail -3)"
    fi
  done
  sidecar_stop_daemons
}

legs_12_run() {
  leg_begin plugin-sidecar "analyze: the plugin sidecar answers dart analyze's set (cold, result cache, edit, add, delete, part, mixed, rmdir, disk-read delete, plugin edit, unobservable input, off, inherited member plugins, member plugins refused, failed build)"
  local dart="$DARTQ_DART_SDK/bin/dart"
  if [ ! -x "$dart" ]; then
    skip "real Dart SDK not found at $DARTQ_DART_SDK (set DARTQ_DART_SDK)"
    return
  fi
  # The plugin's dependencies on each verified line: what a project on
  # that SDK resolves (`analysis_server_plugin` 0.3.14 on 3.12, 0.3.26 or
  # 0.3.27 on 3.13).
  local asp analyzer
  case "$(head -1 "$DARTQ_DART_SDK/version")" in
    3.12.*) asp='^0.3.14' analyzer='^12.1.0' ;;
    3.13.*) asp='^0.3.26' analyzer='^14.7.0' ;;
    *)
      skip "Dart $(head -1 "$DARTQ_DART_SDK/version") is not a verified line (3.12, 3.13)"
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
  wf "$ws/tools/probe_lints/pubspec.yaml" "name: probe_lints
environment:
  sdk: ^3.12.0
dependencies:
  analysis_server_plugin: $asp
  analyzer: $analyzer
"
  wf "$ws/tools/probe_lints/lib/main.dart" "import 'package:analysis_server_plugin/plugin.dart';
import 'package:analysis_server_plugin/registry.dart';
import 'package:analyzer/analysis_rule/analysis_rule.dart';
import 'package:analyzer/analysis_rule/rule_context.dart';
import 'package:analyzer/analysis_rule/rule_visitor_registry.dart';
import 'package:analyzer/dart/ast/ast.dart';
import 'package:analyzer/dart/ast/visitor.dart';
import 'package:analyzer/dart/element/type.dart';
import 'package:analyzer/error/error.dart';
import 'dart:io';

final plugin = _Probe();

class _Probe extends Plugin {
  @override
  String get name => 'probe_lints';

  @override
  void register(PluginRegistry registry) {
    registry.registerWarningRule(NoFoo());
    registry.registerWarningRule(FooHasBar());
    registry.registerWarningRule(Listed());
  }
}

// Looks into another library's class only while the rule runs.
class FooHasBar extends AnalysisRule {
  FooHasBar() : super(name: 'foo_has_bar', description: code.problemMessage);

  static const LintCode code = LintCode('foo_has_bar', 'A foo whose type has bar.');

  @override
  LintCode get diagnosticCode => code;

  @override
  void registerNodeProcessors(RuleVisitorRegistry registry, RuleContext context) {
    registry.addVariableDeclaration(this, _BarVisitor(this));
  }
}

class _BarVisitor extends SimpleAstVisitor<void> {
  _BarVisitor(this.rule);
  final FooHasBar rule;

  @override
  void visitVariableDeclaration(VariableDeclaration node) {
    var type = node.declaredFragment?.element.type;
    if (node.name.lexeme.startsWith('foo') &&
        type is InterfaceType &&
        type.element.getMethod('bar') != null) {
      rule.reportAtToken(node.name);
    }
  }
}

// Reads listed.txt beside the package's pubspec once per process.
class Listed extends AnalysisRule {
  Listed() : super(name: 'listed', description: code.problemMessage);

  static const LintCode code = LintCode('listed', 'This name is listed.');
  static final _names = <String, Set<String>>{};

  @override
  LintCode get diagnosticCode => code;

  @override
  void registerNodeProcessors(RuleVisitorRegistry registry, RuleContext context) {
    var root = context.package?.root.path;
    if (root == null) return;
    var path = '\$root/listed.txt';
    var names = _names.putIfAbsent(path, () => _read(path));
    registry.addVariableDeclaration(this, _ListedVisitor(this, names));
  }

  static Set<String> _read(String path) {
    var file = File(path);
    if (!file.existsSync()) return {};
    return file.readAsLinesSync().map((line) => line.trim()).toSet();
  }
}

class _ListedVisitor extends SimpleAstVisitor<void> {
  _ListedVisitor(this.rule, this.names);
  final Listed rule;
  final Set<String> names;

  @override
  void visitVariableDeclaration(VariableDeclaration node) {
    if (names.contains(node.name.lexeme)) {
      rule.reportAtToken(node.name);
    }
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
  wf "$ws/lib/t.dart" 'class Thing {
  void baz() {}
}
'
  wf "$ws/lib/u.dart" "import 't.dart';
var fooThing = Thing();
"
  wf "$ws/lib/v.dart" 'var fooListed = 1;
var plain = 2;
'
  wf "$ws/listed.txt" 'fooListed
'
  if ! ( cd "$ws" && "$dart" pub get --offline ) >"$EVIDENCE/sc-pubget.log" 2>&1; then
    skip "the fixture does not resolve offline (see sc-pubget.log)"
    return
  fi
  # The sidecar host's own result cache is under test: the library
  # cache would answer some of these runs before the host is asked.
  local -a env_dart=(env "DARTQ_DART=$dart" DARTQ_LIBRARY_CACHE=0)
  oracle() { ( cd "$ws" && "$dart" analyze --format=json . ) >"$EVIDENCE/$1.out" 2>"$EVIDENCE/$1.err"; }
  dq() {
    local id="$1"; shift
    ( cd "$ws" && "$@" "$DARTQ" analyze --stats --format json . ) >"$EVIDENCE/$id.out" 2>"$EVIDENCE/$id.err"
  }

  # A first run whose plugin host is not built does not wait for the
  # build: its own server runs the plugins, as dart analyze does, while
  # the host builds and analyzes beside it. Once the daemon is idle the
  # plugins go to the host, and the next edit is taken in place.
  oracle sc-oracle-cold
  dq sc-build "${env_dart[@]}"
  assert_contains "$(err_of sc-build)" "is building" "a first run does not wait for the host build"
  sidecar_same sc-oracle-cold sc-build "a first run beside the build: the same set as dart analyze"
  assert_contains "$(sidecar_events)" "library cache off for this tree (the main server runs the plugins itself)" \
    "a server running the plugins itself loads no capture to store"
  if await_sidecar_switch; then
    ok "the idle daemon hands the plugins to the host it built"
  else
    bad "the idle daemon hands the plugins to the host it built" "$(sidecar_events | tail -5)"
  fi
  local starts
  starts="$(sidecar_events | grep -c 'analyzer pid .* started')"
  wf "$ws/lib/v.dart" 'var fooListed = 1;
var plain = 2;
var fooSwitched = 3;
'
  oracle sc-oracle-switched
  dq sc-switched "${env_dart[@]}"
  assert_contains "$(err_of sc-switched)" "plugin sidecar on" "the edit after the switch runs on the host"
  sidecar_same sc-oracle-switched sc-switched "the edit after the switch: the same set as dart analyze"
  assert_eq "$(sidecar_events | grep -c 'analyzer pid .* started')" "$starts" "the edit after the switch is taken in place"
  wf "$ws/lib/v.dart" 'var fooListed = 1;
var plain = 2;
'
  sidecar_stop_daemons
  dq sc-cold "${env_dart[@]}"
  assert_contains "$(err_of sc-cold)" "plugin sidecar on" "--stats names the sidecar"
  sidecar_same sc-oracle-cold sc-cold "cold: the same set as dart analyze"
  assert_contains "$(cat "$EVIDENCE/sc-cold.out")" "no_foo" "the plugin's diagnostic is in it"

  dq sc-rerun "${env_dart[@]}"
  sidecar_same sc-oracle-cold sc-rerun "unchanged re-run: the same set"

  # The result cache: a dead daemon's successor, one file edited, gets
  # every other library from the host's cache.
  sidecar_stop_daemons
  wf "$ws/lib/a.dart" 'var foo = 1;
int unused() => missing;
var tail = 0;
'
  oracle sc-oracle-cached
  dq sc-cached "${env_dart[@]}"
  sidecar_same sc-oracle-cached sc-cached "a dead daemon's successor: the same set"
  if [ "$(sidecar_served sc-cached)" -gt 0 ]; then
    ok "the successor's host served libraries from its cache"
  else
    bad "the successor's host served libraries from its cache" "$(err_of sc-cached | tail -3)"
  fi
  if ls "$XDG_CACHE_HOME"/dartq/plugin-host/*/plugin-inputs.json >/dev/null 2>&1 &&
    grep -q 'listed.txt' "$XDG_CACHE_HOME"/dartq/plugin-host/*/plugin-inputs.json; then
    ok "the plugin's file read is a recorded input"
  else
    bad "the plugin's file read is a recorded input" "no listed.txt in plugin-inputs.json"
  fi

  # A dependency's API change reaches the library whose rule looked into
  # it, cached or not.
  wf "$ws/lib/t.dart" 'class Thing {
  void baz() {}
  void bar() {}
}
'
  oracle sc-oracle-api
  dq sc-api "${env_dart[@]}"
  sidecar_same sc-oracle-api sc-api "a dependency's API change: the same set"
  assert_contains "$(cat "$EVIDENCE/sc-api.out")" "foo_has_bar" "the rule sees the new member"
  sidecar_stop_daemons
  wf "$ws/lib/t.dart" 'class Thing {
  void baz() {}
}
'
  oracle sc-oracle-api-cold
  dq sc-api-cold "${env_dart[@]}"
  sidecar_same sc-oracle-api-cold sc-api-cold "the API change reverted under a dead daemon: the same set"

  # An input the plugin read: the live host restarts (its static holds
  # the old list), and a dead daemon's successor misses the old entries.
  wf "$ws/listed.txt" 'plain
'
  oracle sc-oracle-listed
  dq sc-listed "${env_dart[@]}"
  sidecar_same sc-oracle-listed sc-listed "an input file change under a live host: the same set"
  assert_contains "$(cat "$EVIDENCE/sc-listed.out")" '"code":"listed"' "the rule reads the new list"
  # (One Dart edit keeps the answered-turn record from serving it.)
  sidecar_stop_daemons
  wf "$ws/listed.txt" 'fooListed
'
  wf "$ws/lib/a.dart" 'var foo = 1;
int unused() => missing;
'
  oracle sc-oracle-listed-cold
  dq sc-listed-cold "${env_dart[@]}"
  sidecar_same sc-oracle-listed-cold sc-listed-cold "an input file change under a dead daemon: the same set"
  assert_contains "$(err_of sc-listed-cold)" "results: 0 served" "the moved input left no entry standing"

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
  # Additions and deletions run on the live servers.
  sidecar_kept "add and delete keep the analyzer"

  # A part its library already names: the library's missing-part error
  # goes, the part's own rows (a plugin row among them) come.
  wf "$ws/lib/l.dart" "part 'p.dart';
var lValue = pValue;
"
  dq sc-partlib "${env_dart[@]}"
  wf "$ws/lib/p.dart" "part of 'l.dart';
var pValue = 1;
var fooP = 2;
"
  oracle sc-oracle-part
  dq sc-part "${env_dart[@]}"
  sidecar_same sc-oracle-part sc-part "part add: the same set"

  # The library drops its part: dart analyze reports nothing for a part
  # no library includes, so the plugin rows the part had go with it.
  wf "$ws/lib/l.dart" 'var lValue = 1;
'
  oracle sc-oracle-orphan
  dq sc-orphan "${env_dart[@]}"
  sidecar_same sc-oracle-orphan sc-orphan "a part its library dropped: the same set"
  wf "$ws/lib/l.dart" "part 'p.dart';
var lValue = pValue;
"
  dq sc-part-back "${env_dart[@]}"
  sidecar_same sc-oracle-part sc-part-back "the part taken back: the same set"

  # One round of two additions (one in a new directory), one deletion and
  # one edit; then the directory goes whole.
  wf "$ws/lib/d/e.dart" "import '../c.dart';
var fooE = cValue;
"
  wf "$ws/lib/c.dart" 'var cValue = 1;
'
  rm "$ws/lib/p.dart"
  wf "$ws/lib/a.dart" 'var foo = 1;
var foo3 = 3;
'
  oracle sc-oracle-mixed
  dq sc-mixed "${env_dart[@]}"
  sidecar_same sc-oracle-mixed sc-mixed "mixed additions, deletions and an edit: the same set"
  rm -r "$ws/lib/d"
  oracle sc-oracle-rmdir
  dq sc-rmdir "${env_dart[@]}"
  sidecar_same sc-oracle-rmdir sc-rmdir "directory delete: the same set"
  sidecar_kept "parts, mixed rounds and directory deletes keep the analyzer"

  # A file the server never got as an overlay (not UTF-8, so it reads it
  # from disk): its deletion is the server's own file watcher's too, and
  # the live server still answers dart analyze's set.
  printf 'var latin = 1; // caf\xe9\n' >"$ws/lib/latin.dart"
  dq sc-latin "${env_dart[@]}"
  rm "$ws/lib/latin.dart"
  oracle sc-oracle-latin
  dq sc-latin-del "${env_dart[@]}"
  sidecar_same sc-oracle-latin sc-latin-del "a deletion of a file read from disk: the same set"
  sidecar_kept "a deletion of a file read from disk keeps the analyzer"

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

  # The library cache on, a live daemon: a file switched between two
  # states it analyzed is answered ahead of the settle, the plugin's rows
  # (present in one state, absent in the other) included.
  local -a env_lib=(env "DARTQ_DART=$dart" DARTQ_LIBRARY_CACHE=1)
  local switch_a switch_b='var plainSwitched = 1;
'
  switch_a="$(cat "$ws/lib/a.dart")
"
  sidecar_switch sc-early "$switch_a" "$switch_b"
  assert_contains "$(cat "$EVIDENCE/sc-early-oracle-a1.out")" "no_foo" "the first state has the plugin's row"
  if [ "$(grep -c 'ahead of the settle (.*the settled answer matched)' "$EVIDENCE/sc-early-events.log")" = 4 ] &&
    ! grep -q 'the settled answer differed\|the settle did not answer' "$EVIDENCE/sc-early-events.log"; then
    ok "each switch back was answered ahead of the settle, as it settled"
  else
    bad "each switch back was answered ahead of the settle, as it settled" \
      "$(grep 'settle' "$EVIDENCE/sc-early-events.log" | tail -4)"
  fi

  # With no daemon up, a record and the library cache answer for a host
  # that records every input its plugins read.
  sidecar_cold sc-cold-pinned 1

  # Plugin code that reads the clock: the rebuilt host runs without the
  # result cache, and still answers the oracle's set.
  printf '// DateTime.now() would make the rules time-dependent.\n' >>"$ws/tools/probe_lints/lib/main.dart"
  sidecar_stop_daemons
  dq sc-clock-build "${env_dart[@]}"
  if await_host_build "$EVIDENCE/sc-clock-build.err"; then
    sidecar_stop_daemons
  fi
  oracle sc-oracle-clock
  dq sc-clock "${env_dart[@]}"
  sidecar_same sc-oracle-clock sc-clock "a plugin reading the clock: the same set"
  if grep -q '^off: .*DateTime.now' "$XDG_CACHE_HOME"/dartq/plugin-host/*/result-cache &&
    [ "$(sidecar_served sc-clock)" = 0 ]; then
    ok "a plugin reading the clock runs without the result cache"
  else
    bad "a plugin reading the clock runs without the result cache" "$(err_of sc-clock | tail -3)"
  fi

  # A host whose plugin code reads the clock records no input that pins
  # its rows: a live daemon never answers ahead of its settle.
  sidecar_switch sc-clock-early "$switch_a" "$switch_b"
  if grep -q 'ahead of the settle' "$EVIDENCE/sc-clock-early-events.log"; then
    bad "a host reading the clock is never answered ahead of the settle" \
      "$(grep 'ahead of the settle' "$EVIDENCE/sc-clock-early-events.log" | tail -2)"
  else
    ok "a host reading the clock is never answered ahead of the settle"
  fi
  if grep -q 'library cache saved' "$EVIDENCE/sc-clock-early-events.log"; then
    bad "a host reading the clock writes no library cache entry" \
      "$(grep 'library cache saved' "$EVIDENCE/sc-clock-early-events.log" | tail -1)"
  else
    ok "a host reading the clock writes no library cache entry"
  fi
  # Nor does a daemon-less run replay its rows from a record or the
  # library cache.
  sidecar_cold sc-cold-clock 0

  # The hosts are a cache face of their own.
  "$DARTQ" cache stats >"$EVIDENCE/sc-cache.out" 2>&1
  assert_contains "$(cat "$EVIDENCE/sc-cache.out")" '"face":"plugin-host"' \
    "cache stats counts the plugin hosts"

  dq sc-off "${env_dart[@]}" DARTQ_PLUGIN_SIDECAR=0
  assert_contains "$(err_of sc-off)" "plugin sidecar off" "the off switch says so"
  sidecar_same sc-oracle-plugin sc-off "off: the main server's plugins, the same set"
  # A file the main server's plugins read moved: no walk records it, so
  # the server restarts and its plugins read the file again.
  printf 'plain\nfooListed\n' >"$ws/listed.txt"
  oracle sc-oracle-off-listed
  dq sc-off-listed "${env_dart[@]}" DARTQ_PLUGIN_SIDECAR=0
  sidecar_same sc-oracle-off-listed sc-off-listed "off: an input file the plugins read, the same set"
  assert_contains "$(cat "$EVIDENCE/sc-off-listed.out")" '"code":"listed"' "the plugins read the new list"
  printf 'fooListed\n' >"$ws/listed.txt"

  # A pub workspace whose member package's options include the root
  # options file: the member inherits the root's plugins (dart analyze
  # runs them there), and the sidecar serves that shape too.
  local members="$E2E_WORK/sidecar-members"
  wf "$members/pubspec.yaml" 'name: sidecar_members
environment:
  sdk: ^3.12.0
workspace:
  - packages/inner
  - packages/multi
'
  # The root options file carries diagnostics of its own (an unknown
  # lint, an unknown error code) and plugin diagnostics entries the
  # analyzer does not validate: the main server reads it through the
  # blanked overlay, every member includes it.
  wf "$members/analysis_options.yaml" 'plugins:
  probe_lints:
    path: ../sidecar/tools/probe_lints
    diagnostics:
      no_foo: warning
      no_such_rule: error
linter:
  rules:
    - not_a_real_rule
analyzer:
  errors:
    bogus_code: ignore
'
  wf "$members/lib/a.dart" 'var foo = 1;
'
  wf "$members/packages/inner/pubspec.yaml" 'name: inner
resolution: workspace
environment:
  sdk: ^3.12.0
'
  wf "$members/packages/inner/analysis_options.yaml" 'include: ../../analysis_options.yaml
'
  wf "$members/packages/inner/lib/i.dart" 'var fooInner = 1;
int unused() => missing;
'
  # A member that reaches the root through a file of its own, each level
  # adding options (and diagnostics) of its own.
  wf "$members/packages/multi/pubspec.yaml" 'name: multi
resolution: workspace
environment:
  sdk: ^3.12.0
'
  wf "$members/packages/multi/analysis_options.yaml" 'include: mid.yaml
linter:
  rules:
    - also_not_a_rule
'
  wf "$members/packages/multi/mid.yaml" 'include: ../../analysis_options.yaml
analyzer:
  errors:
    another_bogus: error
'
  wf "$members/packages/multi/lib/m.dart" 'var fooMulti = 1;
'
  if ( cd "$members" && "$dart" pub get --offline ) >"$EVIDENCE/sc-members-pubget.log" 2>&1; then
    oracle_members() { ( cd "$members" && "$dart" analyze --format=json . ) >"$EVIDENCE/$1.out" 2>"$EVIDENCE/$1.err"; }
    dq_members() {
      ( cd "$members" && "${env_dart[@]}" "$DARTQ" analyze --stats --scope workspace --format json . ) \
        >"$EVIDENCE/$1.out" 2>"$EVIDENCE/$1.err"
    }
    dq_members sc-members-build
    if await_host_build "$EVIDENCE/sc-members-build.err"; then
      sidecar_stop_daemons
    fi
    oracle_members sc-oracle-members
    dq_members sc-members
    assert_contains "$(err_of sc-members)" "plugin sidecar on" "a member inheriting the root's plugins keeps the sidecar"
    sidecar_same sc-oracle-members sc-members "inherited plugins: the same set as dart analyze"
    assert_contains "$(grep -o '"code":"no_foo"[^}]*packages/inner/lib/i.dart' "$EVIDENCE/sc-members.out")" \
      "packages/inner/lib/i.dart" "the inherited plugin reports in the member"
    wf "$members/packages/inner/lib/i.dart" 'var fooInner = 1;
var fooEdited = 2;
'
    oracle_members sc-oracle-members-edit
    dq_members sc-members-edit
    sidecar_same sc-oracle-members-edit sc-members-edit "inherited plugins after a member edit: the same set"
    wf "$members/packages/inner/lib/j.dart" 'var fooAdded = 3;
'
    oracle_members sc-oracle-members-add
    dq_members sc-members-add
    sidecar_same sc-oracle-members-add sc-members-add "inherited plugins after a member file add: the same set"
    assert_contains "$(grep -o '"code":"no_foo"[^}]*packages/multi/lib/m.dart' "$EVIDENCE/sc-members-add.out")" \
      "packages/multi/lib/m.dart" "the plugin inherited through two includes reports"
    assert_contains "$(cat "$EVIDENCE/sc-members-add.out")" "included_file_warning" \
      "the root options file's own diagnostics reach the members"
    # A member that includes the root and configures plugins of its own:
    # unproven, so the main server runs the plugins, and every Dart edit
    # under it restarts that server.
    wf "$members/packages/inner/analysis_options.yaml" 'include: ../../analysis_options.yaml
plugins:
  probe_lints:
    path: ../../../sidecar/tools/probe_lints
    diagnostics:
      no_foo: error
'
    oracle_members sc-oracle-members-own
    dq_members sc-members-own
    assert_contains "$(err_of sc-members-own)" "plugin sidecar off" "a member's own plugins refuse the sidecar"
    sidecar_same sc-oracle-members-own sc-members-own "a member's own plugins: the same set as dart analyze"
    local restarts
    restarts="$(sidecar_rebuilds)"
    wf "$members/packages/inner/lib/j.dart" 'var fooAdded = 3;
var fooAgain = 4;
'
    oracle_members sc-oracle-members-own-edit
    dq_members sc-members-own-edit
    sidecar_same sc-oracle-members-own-edit sc-members-own-edit "an edit under the main server's plugins: the same set"
    if [ "$(sidecar_rebuilds)" -gt "$restarts" ]; then
      ok "an edit under the main server's plugins restarts it"
    else
      bad "an edit under the main server's plugins restarts it" "no rebuild restart logged"
    fi
    wf "$members/packages/inner/analysis_options.yaml" 'include: ../../analysis_options.yaml
'
    oracle_members sc-oracle-members-back
    dq_members sc-members-back
    assert_contains "$(err_of sc-members-back)" "plugin sidecar on" "the member's plugins gone, the sidecar is back"
    sidecar_same sc-oracle-members-back sc-members-back "the sidecar back: the same set as dart analyze"
  else
    bad "the member workspace resolves offline" "see sc-members-pubget.log"
  fi

  # A plugin that does not build: the host build fails (its marker spares
  # the next run the attempt), the server runs its own plugins, and the
  # answer is still dart analyze's.
  wf "$ws/tools/probe_lints/lib/main.dart" 'this is not dart
'
  oracle sc-oracle-broken
  dq sc-broken "${env_dart[@]}"
  # The build runs beside the server; its failure is recorded when it lands.
  await_host_build "$EVIDENCE/sc-broken.err" || true
  if ls "$XDG_CACHE_HOME"/dartq/plugin-host/*.failed >/dev/null 2>&1; then
    ok "the failed build is recorded"
  else
    bad "the failed build is recorded" "no <key>.failed marker"
  fi
  sidecar_same sc-oracle-broken sc-broken "a failed host build falls back to the same set"

  # The resident daemons (and their server and host children, one
  # process group each) go before the zero-orphan sweep.
  sidecar_stop_daemons
}
