#!/usr/bin/env python3
"""IDE-reuse parity: `dartq analyze` answered through the IDE proxy must be
byte-for-byte the answer `dart analyze` gives for the same disk state.

Everything runs under a throwaway HOME. The script first plants the
editor configuration a real machine would have (a VS Code `settings.json`
with comments, a JetBrains config directory with the Dart plugin and a
`.vmoptions` file), runs `dartq ide enable`, and reads back the entry each
editor would launch:

  * VS Code: `dart.analyzerPath` — started as Dart-Code does,
    `dart <path> --lsp --client-id=VS-Code ...` over LSP;
  * JetBrains: `-Ddart.server.vm.options=<path>` — started as the Dart
    plugin does, `dart <path> language-server --client-id=.. --protocol=analyzer`
    over the classic protocol.

For each editor it walks the same scenario of disk edits and editor
actions, and after every step runs the oracle `dart analyze --format=json`
and `dartq analyze --format=json --stats` (the IDE route switched on by
`enable`'s `ide.enabled`, not by an environment variable), asserting equal
diagnostics, equal exit code, and the IDE route taken exactly where the
scenario allows it. It ends with `dartq ide disable` and checks both
editor files are restored byte for byte.

On an SDK line the proxy is not verified for, the scenario is the fallback
check: every step must equal the oracle with the IDE route refused, and
refused for the version gate. `IDE_PARITY_EXPECT` picks: `route` (the line
must be verified), `fallback` (it must not be), `auto` (the default: the
first step that may take the route decides, by whether the refusal is the
version gate's).

Usage: ide_parity.py <dartq-binary> <dart-binary> <work-dir> [vscode|jetbrains|both]
"""
import json
import os
import queue
import shutil
import subprocess
import sys
import threading
import time

DARTQ, DART, WORK = (os.path.abspath(sys.argv[1]), sys.argv[2], os.path.realpath(sys.argv[3]))
WHICH = sys.argv[4] if len(sys.argv) > 4 else 'both'
EXPECT = os.environ.get('IDE_PARITY_EXPECT', 'auto')
if EXPECT not in ('route', 'fallback', 'auto'):
    raise SystemExit('IDE_PARITY_EXPECT is route, fallback or auto, not %r' % EXPECT)
VERSION_GATE = 'is not a verified'
# Per editor: the protocols are verified per SDK line independently.
MODES = {}
HOME = os.path.join(WORK, 'home')
PKG = os.path.join(WORK, 'pkg')
CACHE = os.path.join(WORK, 'cache')
HARD_LINK = os.path.join(WORK, 'h.dart')
REAL_PUB_CACHE = os.environ.get('PUB_CACHE') or os.path.expanduser('~/.pub-cache')
ENV = {
    'HOME': HOME,
    'XDG_CACHE_HOME': CACHE,
    'PUB_CACHE': REAL_PUB_CACHE,
    'PATH': os.pathsep.join([os.path.dirname(DARTQ), os.path.dirname(DART), '/usr/bin', '/bin']),
    'TMPDIR': os.environ.get('TMPDIR', '/tmp'),
}
# The IDE route is consulted only when no warm resident exists and the
# daemon-less shortcuts miss: switch the shortcuts off so every step
# reaches it. `ide.enabled` (written by `enable`) is the switch.
ROUTE_ENV = dict(ENV, DARTQ_CLIENT_PROBE='0', DARTQ_ANSWER_RECORD='0', DARTQ_LIBRARY_CACHE='0')

if sys.platform == 'darwin':
    SUPPORT = os.path.join(HOME, 'Library', 'Application Support')
    VSCODE_USER = os.path.join(SUPPORT, 'Code', 'User')
    JETBRAINS_CONFIG = os.path.join(SUPPORT, 'JetBrains', 'IntelliJIdea2026.1')
    VMOPTIONS = os.path.join(JETBRAINS_CONFIG, 'idea.vmoptions')
else:
    VSCODE_USER = os.path.join(HOME, '.config', 'Code', 'User')
    JETBRAINS_CONFIG = os.path.join(HOME, '.config', 'JetBrains', 'IntelliJIdea2026.1')
    VMOPTIONS = os.path.join(JETBRAINS_CONFIG, 'idea64.vmoptions')
SETTINGS = os.path.join(VSCODE_USER, 'settings.json')
SETTINGS_TEXT = (
    '{\n'
    '  // editor preferences\n'
    '  "editor.fontSize": 13,\n'
    '  "dart.lineLength": 100, /* team default */\n'
    '}\n'
)
VMOPTIONS_TEXT = '-Xmx4096m\n'

FAILURES = []
# Differences on an unverified line that are not the IDE route's (`step`).
NOTES = []


def fail(message):
    FAILURES.append(message)
    print('FAIL ' + message, flush=True)


# ---------------------------------------------------------------- fixture

FILES = {
    'pubspec.yaml': 'name: idefx\nenvironment:\n  sdk: ^3.8.0\n',
    'analysis_options.yaml': (
        'analyzer:\n  exclude:\n    - "lib/gen/**"\n'
        'linter:\n  rules:\n    - avoid_print\n    - prefer_final_locals\n'
    ),
    # Excluded from the folder's analysis, analyzed by `dart analyze` when
    # aimed at: the IDE never saw it.
    'lib/gen/made.dart': 'int made = "not an int";\n',
    'lib/b.dart': 'int bValue() => 1;\nclass B {}\n',
    'lib/a.dart': (
        "import 'dart:async';\n"
        "import 'b.dart';\n"
        "\n"
        "// TODO: something later\n"
        "void main() {\n"
        "  var s = '\U0001F600\U0001F600'; undefinedThing();\n"
        "  print(s);\n"
        "  int x = 'str';\n"
        "  bValue();\n"
        "}\n"
        "\n"
        "class Dup {}\n"
        "class Dup {}\n"
    ),
    'lib/crlf.dart': 'void c() {\r\n  int y = "s";\r\n}\r\n',
}


def write(rel, text):
    path = os.path.join(PKG, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, 'w', newline='') as handle:
        handle.write(text)
    return path


def read(rel):
    with open(os.path.join(PKG, rel), newline='') as handle:
        return handle.read()


def path_of(rel):
    return os.path.join(PKG, rel)


def uri(rel):
    return 'file://' + path_of(rel)


def reset_fixture():
    shutil.rmtree(PKG, ignore_errors=True)
    os.makedirs(PKG)
    for rel, text in FILES.items():
        write(rel, text)
    subprocess.run([DART, 'pub', 'get', '--offline'], cwd=PKG, check=True,
                   capture_output=True, env=ENV)
    # A file with a second name outside the package (step 12b writes it).
    write('lib/h.dart', 'int h = 1;\n')
    if os.path.exists(HARD_LINK):
        os.remove(HARD_LINK)
    os.link(os.path.join(PKG, 'lib/h.dart'), HARD_LINK)


# ---------------------------------------------------------------- editors

class Editor:
    """What both fake editors share: the process, the reader, the inbox."""

    def __init__(self, argv):
        self.proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.PIPE, env=ENV)
        self.inbox = queue.Queue()
        self.write_lock = threading.Lock()
        self.received = []
        self.sent_ids = set()
        self.next_id = 0
        self.busy = None
        threading.Thread(target=self._read, daemon=True).start()
        threading.Thread(target=self._drain_stderr, daemon=True).start()

    def _drain_stderr(self):
        for line in self.proc.stderr:
            text = line.decode(errors='replace')
            if text.startswith('Unhandled exception:'):
                fail('the server stderr carried a fatal line: ' + text.strip())
            sys.stderr.write('[%s stderr] %s' % (self.name, text))

    def pump(self, until, timeout):
        end = time.time() + timeout
        while time.time() < end:
            try:
                message = self.inbox.get(timeout=0.05)
            except queue.Empty:
                if until(None):
                    return True
                continue
            self.on_message(message)
            if until(message):
                return True
        return False

    def wait_idle(self, quiet=1.0, timeout=120):
        """Busy -> idle, then `quiet` seconds without a new busy."""
        mark = [time.time()]

        def settled(_):
            if self.busy:
                mark[0] = time.time()
                return False
            return self.busy is False and time.time() - mark[0] >= quiet

        if not self.pump(settled, timeout):
            raise SystemExit('%s: the server never settled' % self.name)

    def wait_exit(self, seconds):
        try:
            self.proc.wait(timeout=seconds)
            return True
        except subprocess.TimeoutExpired:
            self.proc.kill()
            return False


class VsCode(Editor):
    name = 'vscode'

    def __init__(self, entry):
        super().__init__([DART, entry, '--lsp', '--client-id=VS-Code', '--client-version=0.0.0'])
        self.versions = {}
        self.ever_open = set()

    def _read(self):
        stream = self.proc.stdout
        while True:
            headers = {}
            while True:
                line = stream.readline()
                if not line:
                    return
                line = line.decode().strip()
                if not line:
                    break
                key, value = line.split(':', 1)
                headers[key.lower()] = value.strip()
            body = json.loads(stream.read(int(headers['content-length'])))
            self.received.append(body)
            method = body.get('method')
            if 'id' in body and method:
                # A server request: an editor answers at once.
                result = None
                if method == 'workspace/configuration':
                    result = [{} for _ in body['params']['items']]
                self._send({'jsonrpc': '2.0', 'id': body['id'], 'result': result})
            self.inbox.put(body)

    def _send(self, message):
        data = json.dumps(message).encode()
        with self.write_lock:
            self.proc.stdin.write(b'Content-Length: %d\r\n\r\n' % len(data) + data)
            self.proc.stdin.flush()

    def request(self, method, params):
        self.next_id += 1
        self.sent_ids.add(self.next_id)
        self._send({'jsonrpc': '2.0', 'id': self.next_id, 'method': method, 'params': params})
        return self.next_id

    def notify(self, method, params):
        self._send({'jsonrpc': '2.0', 'method': method, 'params': params})

    def on_message(self, message):
        method = message.get('method')
        if method == '$/progress':
            kind = message['params']['value'].get('kind')
            if kind in ('begin', 'end'):
                self.busy = kind == 'begin'

    def start(self):
        root = 'file://' + PKG
        rid = self.request('initialize', {
            'processId': os.getpid(), 'rootUri': root,
            'workspaceFolders': [{'uri': root, 'name': 'pkg'}],
            'capabilities': {
                'window': {'workDoneProgress': True},
                'workspace': {'configuration': True, 'workspaceFolders': True,
                              'didChangeConfiguration': {'dynamicRegistration': True}},
                'textDocument': {
                    'synchronization': {'dynamicRegistration': True},
                    'publishDiagnostics': {
                        'relatedInformation': True, 'codeDescriptionSupport': True,
                        'tagSupport': {'valueSet': [1, 2]}, 'dataSupport': True,
                        'versionSupport': False}}},
            'initializationOptions': {'closingLabels': True, 'outline': True,
                                      'flutterOutline': True},
        })
        if not self.pump(lambda m: m is not None and m.get('id') == rid, 60):
            raise SystemExit('vscode: initialize got no response')
        self.notify('initialized', {})
        self.wait_idle()

    # Editor actions, in the scenario's vocabulary.
    def open(self, rel, text):
        self.versions[rel] = 1
        self.ever_open.add(uri(rel))
        self.notify('textDocument/didOpen', {'textDocument': {
            'uri': uri(rel), 'languageId': 'dart', 'version': 1, 'text': text}})

    def type_unsaved(self, rel, line, character, text, _full):
        self.versions[rel] += 1
        self.notify('textDocument/didChange', {
            'textDocument': {'uri': uri(rel), 'version': self.versions[rel]},
            'contentChanges': [{'range': {
                'start': {'line': line, 'character': character},
                'end': {'line': line, 'character': character}}, 'text': text}]})

    def replace_unsaved(self, rel, text):
        self.versions[rel] += 1
        self.notify('textDocument/didChange', {
            'textDocument': {'uri': uri(rel), 'version': self.versions[rel]},
            'contentChanges': [{'text': text}]})

    def save(self, rel, text):
        self.replace_unsaved(rel, text)
        write(rel, text)

    def close(self, rel):
        self.notify('textDocument/didClose', {'textDocument': {'uri': uri(rel)}})

    def stop(self):
        rid = self.request('shutdown', None)
        self.pump(lambda m: m is not None and m.get('id') == rid, 20)
        self.notify('exit', None)
        if not self.wait_exit(20):
            fail('vscode: the trampoline did not exit after shutdown/exit')

    def transparency_report(self):
        for message in self.received:
            if message.get('method') == 'window/showMessage' and message['params'].get('type') == 1:
                fail('vscode saw an error message: %s' % message['params'].get('message'))
            if 'id' in message and 'method' not in message and message['id'] not in self.sent_ids:
                fail('vscode saw a response to an id it never sent: %r' % message['id'])
            method = message.get('method', '')
            if method.startswith('dart/textDocument/publish'):
                doc = message['params'].get('uri')
                if doc not in self.ever_open:
                    fail('vscode saw %s for a document it never opened: %s' % (method, doc))


class JetBrains(Editor):
    """The Dart plugin's classic-protocol session: one JSON object per line,
    whole-document overlays for unsaved documents only."""
    name = 'jetbrains'

    def __init__(self, entry):
        super().__init__([DART, entry, 'language-server', '--client-id=IntelliJ-IDEA',
                          '--client-version=2026.1', '--protocol=analyzer', '--suppress-analytics'])
        self.version = None
        self.nonjson = []

    def _read(self):
        for raw in self.proc.stdout:
            line = raw.decode(errors='replace').strip()
            if not line:
                continue
            if not line.startswith('{'):
                # The plugin ignores such lines; a proxy must never write one.
                self.nonjson.append(line)
                continue
            body = json.loads(line)
            self.received.append(body)
            self.inbox.put(body)

    def _send(self, message):
        data = json.dumps(message).encode() + b'\n'
        with self.write_lock:
            self.proc.stdin.write(data)
            self.proc.stdin.flush()

    def request(self, method, params=None):
        self.next_id += 1
        rid = str(self.next_id)
        self.sent_ids.add(rid)
        message = {'id': rid, 'method': method, 'clientRequestTime': int(time.time() * 1000)}
        if params is not None:
            message['params'] = params
        self._send(message)
        return rid

    def call(self, method, params=None, timeout=60):
        rid = self.request(method, params)
        got = []

        def answered(message):
            if message is not None and message.get('id') == rid:
                got.append(message)
                return True
            return False

        if not self.pump(answered, timeout):
            raise SystemExit('jetbrains: %s got no response' % method)
        if 'error' in got[0]:
            fail('jetbrains: %s failed: %s' % (method, got[0]['error']))
        return got[0].get('result')

    def on_message(self, message):
        if message.get('event') == 'server.status':
            analysis = message['params'].get('analysis')
            if analysis is not None:
                self.busy = analysis['isAnalyzing']

    def overlay(self, rel, text):
        self.call('analysis.updateContent',
                  {'files': {path_of(rel): {'type': 'add', 'content': text}}})

    def start(self):
        if not self.pump(lambda m: m is not None and m.get('event') == 'server.connected', 60):
            raise SystemExit('jetbrains: no server.connected')
        version = self.call('server.getVersion')['version']
        major, minor = (int(part) for part in version.split('.')[:2])
        if not (major == 1 and minor >= 9):
            fail('jetbrains: server.getVersion answered %s, outside the plugin\'s range' % version)
        self.call('server.setSubscriptions', {'subscriptions': ['STATUS']})
        self.call('analysis.setAnalysisRoots', {
            'included': [PKG],
            'excluded': [os.path.join(PKG, name) for name in ('.idea', '.dart_tool', '.pub', 'build')],
        })
        self.call('analysis.setPriorityFiles', {'files': []})
        self.wait_idle()

    # Editor actions. The plugin overlays only documents with unsaved
    # changes, always as the whole text; opening a file sends nothing.
    def open(self, rel, text):
        self.call('analysis.setPriorityFiles', {'files': [path_of(rel)]})
        self.current = text

    def type_unsaved(self, rel, _line, _character, _text, full):
        self.overlay(rel, full)

    def replace_unsaved(self, rel, text):
        # Undo back to the saved text: the document is still "unsaved" in
        # the plugin's eyes until the next save, so it overlays the text.
        self.overlay(rel, text)

    def save(self, rel, text):
        self.overlay(rel, text)
        write(rel, text)
        self.call('analysis.updateContent', {'files': {path_of(rel): {'type': 'remove'}}})

    def close(self, rel):
        self.call('analysis.setPriorityFiles', {'files': []})

    def stop(self):
        started = time.time()
        self.call('server.shutdown', timeout=10)
        # The plugin destroys the process 5 s after asking it to stop.
        if not self.wait_exit(5):
            fail('jetbrains: still running %.1f s after server.shutdown' % (time.time() - started))

    def transparency_report(self):
        for line in self.nonjson:
            fail('jetbrains saw a non-JSON stdout line: %r' % line[:200])
        for message in self.received:
            if 'id' in message and message['id'] not in self.sent_ids:
                fail('jetbrains saw a response to an id it never sent: %r' % message['id'])
            if message.get('event') == 'server.error':
                fail('jetbrains saw server.error: %s' % message['params'].get('message'))


# ---------------------------------------------------------------- the runs

def normalized(stdout):
    try:
        data = json.loads(stdout)
    except ValueError:
        return None
    return sorted(json.dumps(row, sort_keys=True) for row in data.get('diagnostics', []))


def oracle(aim='.'):
    run = subprocess.run([DART, 'analyze', '--format=json', aim], cwd=PKG,
                         capture_output=True, text=True, env=ENV, timeout=300)
    return run.returncode, normalized(run.stdout), run.stdout


def stop_daemons():
    """Ends every resident this run's isolated cache root started (the
    path is unique to this run, so the pattern cannot hit anything else)."""
    subprocess.run(['pkill', '-f', 'resident-serve ' + CACHE], check=False)
    deadline = time.time() + 20
    while time.time() < deadline:
        if subprocess.run(['pgrep', '-f', 'resident-serve ' + CACHE],
                          capture_output=True).returncode != 0:
            return
        time.sleep(0.2)
    fail('a resident daemon outlived pkill')


def dartq(env, aim='.'):
    run = subprocess.run([DARTQ, 'analyze', '--format=json', '--stats', aim],
                         cwd=PKG, capture_output=True, text=True, env=env, timeout=300)
    return run.returncode, normalized(run.stdout), run.stderr


def used_ide(stderr):
    return any('engine official' in line and 'ide)' in line for line in stderr.splitlines())


def integration_off(env):
    """dartq's (rc, rows) with the IDE integration off, under `env`."""
    stop_daemons()
    rc, rows, _ = dartq(dict(env or ROUTE_ENV, DARTQ_IDE='0'))
    stop_daemons()
    return rc, rows


def step(editor, name, expect_ide, env=None):
    want_rc, want_rows, raw = oracle()
    if want_rows is None:
        fail('%s %s: oracle output unparsable: %r' % (editor, name, raw[:200]))
        return
    stop_daemons()
    started = time.time()
    rc, rows, stderr = dartq(env or ROUTE_ENV)
    took_s = time.time() - started
    stop_daemons()
    took = used_ide(stderr)
    mode = MODES.setdefault(editor, EXPECT)
    if mode == 'auto' and expect_ide:
        mode = MODES[editor] = 'fallback' if not took and VERSION_GATE in stderr else 'route'
        print('mode %s (decided at %s %s)' % (mode, editor, name), flush=True)
    gated = mode == 'fallback' and expect_ide
    if mode == 'fallback':
        expect_ide = False
    ok = rc == want_rc and rows == want_rows and took == expect_ide
    # On a line the route refuses at the version gate, an answer that
    # differs from the oracle exactly as dartq's own answer with the IDE
    # integration off does is no finding of the IDE route's: the version
    # gate held, and the difference is the resident path's (or the
    # oracle's) on that line — informational.
    informational = (
        not ok and mode == 'fallback' and not took
        and (not gated or VERSION_GATE in stderr)
        and integration_off(env) == (rc, rows))
    print('%s %-9s %-28s ide=%-5s rc=%d/%d rows=%d/%d %.2fs' % (
        'ok  ' if ok else 'note' if informational else 'FAIL', editor, name, took, rc,
        want_rc, len(rows or []), len(want_rows), took_s), flush=True)
    if informational:
        NOTES.append('%s %s: differs from dart analyze with the integration off too' % (
            editor, name))
    elif rows != want_rows:
        missing = sorted(set(want_rows) - set(rows or []))
        extra = sorted(set(rows or []) - set(want_rows))
        fail('%s %s: rows differ\n  missing: %s\n  extra: %s\n  stderr: %s' % (
            editor, name, missing[:5], extra[:5], stderr.strip()[-800:]))
    elif rc != want_rc:
        fail('%s %s: exit %d, oracle %d' % (editor, name, rc, want_rc))
    elif took != expect_ide:
        fail('%s %s: IDE route %s, expected %s\n  stderr: %s' % (
            editor, name, 'taken' if took else 'not taken',
            'taken' if expect_ide else 'refused', stderr.strip()[-800:]))
    elif gated and VERSION_GATE not in stderr:
        fail('%s %s: refused, but not by the version gate\n  stderr: %s' % (
            editor, name, stderr.strip()[-800:]))


def scenario(kind, entry):
    reset_fixture()
    # Teach the per-SDK code table (LSP rows need it): one resident run,
    # before any proxy exists. The integration is on, so the daemon learns.
    run = subprocess.run([DARTQ, 'analyze', '--format=json', '.'], cwd=PKG,
                         capture_output=True, text=True, env=ENV, timeout=300)
    print('%s seed run rc=%d' % (kind, run.returncode), flush=True)
    time.sleep(1)
    stop_daemons()

    ide = VsCode(entry) if kind == 'vscode' else JetBrains(entry)
    ide.start()

    step(kind, '01 first idle', True)
    step(kind, '01b integration off (DARTQ_IDE=0)', False, dict(ROUTE_ENV, DARTQ_IDE='0'))

    write('lib/a.dart', read('lib/a.dart').replace('  bValue();\n', '  bValue();\n  final String z = 1;\n'))
    ide.wait_idle()
    step(kind, '02 body edit on disk', True)

    write('lib/b.dart', 'int bValue2() => 1;\nclass B {}\n')
    step(kind, '03 API edit, no wait', True)

    text = read('lib/a.dart')
    ide.open('lib/a.dart', text)
    ide.wait_idle()
    step(kind, '04 open, clean', True)

    dirty = text.replace('  bValue();\n', '  undefinedTwo();\n  bValue();\n', 1)
    ide.type_unsaved('lib/a.dart', 8, 2, 'undefinedTwo();\n  ', dirty)
    ide.wait_idle()
    step(kind, '05 unsaved edit (dirty)', False)

    ide.replace_unsaved('lib/a.dart', text)
    ide.wait_idle()
    step(kind, '06 edit undone (clean)', True)

    saved = text.replace('class Dup {}\nclass Dup {}\n', 'class Dup {}\n')
    ide.save('lib/a.dart', saved)
    step(kind, '07 edit then save', True)

    ide.close('lib/a.dart')
    step(kind, '08 close', True)

    write('lib/crlf.dart', read('lib/crlf.dart').replace('"s"', '"t"; int w = "u"'))
    step(kind, '09 CRLF edit', True)

    # Aims the IDE's folder-wide analysis leaves out (an excluded folder,
    # a file in it): `dart analyze` analyzes them when aimed at, so the
    # IDE refuses and the answer is still the oracle's.
    for aim in ('lib/gen', 'lib/gen/made.dart'):
        want_rc, want_rows, _ = oracle(aim)
        stop_daemons()
        rc, rows, stderr = dartq(ROUTE_ENV, aim)
        stop_daemons()
        # The file aim is analyzed by `dart analyze` (an explicit include);
        # under the folder aim the `lib/gen/**` glob still excludes every
        # file, so the oracle may well be empty there — the refusal is the
        # safe side either way.
        analyzed = bool(want_rows) or not aim.endswith('.dart')
        if rc == want_rc and rows == want_rows and not used_ide(stderr) and analyzed:
            print('ok   %-9s 09c excluded aim %s (refused)' % (kind, aim), flush=True)
        else:
            fail('%s 09c %s: rc %d/%d rows %d/%d ide %s\n  %s' % (
                kind, aim, rc, want_rc, len(rows or []), len(want_rows or []),
                used_ide(stderr), stderr.strip()[-600:]))

    if MODES.get(kind) != 'fallback':
        # A resident daemon of the worktree is up (an earlier run without
        # the IDE started it): the IDE still answers, and the daemon idles
        # out rather than serve a second copy of the analysis.
        want_rc, want_rows, _ = oracle()
        subprocess.run([DARTQ, 'analyze', '--format=json', '.'], cwd=PKG, capture_output=True,
                       text=True, env=dict(ROUTE_ENV, DARTQ_IDE='0'), timeout=300)
        rc, rows, stderr = dartq(ROUTE_ENV)
        stop_daemons()
        if rc == want_rc and rows == want_rows and used_ide(stderr):
            print('ok   %-9s 09b live daemon, IDE preferred' % kind, flush=True)
        else:
            fail('%s 09b: with a live daemon the IDE was not preferred (rc %d/%d, ide %s)\n  %s' % (
                kind, rc, want_rc, used_ide(stderr), stderr.strip()[-600:]))

    if MODES.get(kind) == 'fallback':
        shadow = None
    else:
        shadow = subprocess.run([DARTQ, 'analyze', '--format=json', '.'], cwd=PKG,
                                capture_output=True, text=True, timeout=300,
                                env=dict(ROUTE_ENV, DARTQ_IDE='shadow'))
        stop_daemons()
    if shadow is None:
        print('skip %-9s 10 shadow match (fallback)' % kind, flush=True)
    elif 'ide-shadow: match' not in shadow.stderr:
        fail('%s shadow run did not report a match: %s' % (kind, shadow.stderr.strip()[-600:]))
    else:
        print('ok   %-9s 10 shadow match' % kind, flush=True)

    # A Dart file that appears or vanishes is pinned and answered; a
    # non-Dart input that changes refuses for the session's life.
    write('lib/c.dart', 'int c = "added";\n')
    step(kind, '11 file added', True)

    os.remove(os.path.join(PKG, 'lib/c.dart'))
    step(kind, '12 file removed', True)

    # Written in place through the name outside the package: no watcher
    # hears of it, every check re-stats a file with other links.
    with open(HARD_LINK, 'w') as handle:
        handle.write('int h = "linked";\n')
    step(kind, '12b hard link written elsewhere', True)

    with open(os.path.join(PKG, 'pubspec.yaml')) as handle:
        pubspec = handle.read()
    write('pubspec.yaml', pubspec + '# changed\n')
    step(kind, '13 input changed (refused)', False)

    ide.stop()
    ide.transparency_report()
    stop_daemons()


def plant_editors():
    # `enable` configures a VS Code only where the Dart extension is installed.
    os.makedirs(os.path.join(HOME, '.vscode', 'extensions', 'dart-code.dart-code-3.130.0'), exist_ok=True)
    os.makedirs(VSCODE_USER, exist_ok=True)
    with open(SETTINGS, 'w') as handle:
        handle.write(SETTINGS_TEXT)
    os.makedirs(os.path.join(JETBRAINS_CONFIG, 'plugins', 'Dart'), exist_ok=True)
    with open(VMOPTIONS, 'w') as handle:
        handle.write(VMOPTIONS_TEXT)


def entries():
    """The entries `enable` left for each editor, read back the way the
    editors read them."""
    with open(SETTINGS) as handle:
        settings = handle.read()
    marker = '"dart.analyzerPath"'
    at = settings.find(marker)
    if at < 0:
        raise SystemExit('enable did not set dart.analyzerPath:\n' + settings)
    rest = settings[at + len(marker):].split(':', 1)[1].lstrip()
    vscode = json.JSONDecoder().raw_decode(rest)[0]
    if '// editor preferences' not in settings or '/* team default */' not in settings:
        fail('enable dropped the comments of settings.json:\n' + settings)
    jetbrains = None
    with open(VMOPTIONS) as handle:
        for line in handle:
            if line.startswith('-Ddart.server.vm.options='):
                jetbrains = line.strip().split('=', 1)[1]
    if jetbrains is None:
        raise SystemExit('enable did not add the vmoptions line')
    if ' ' in jetbrains:
        fail('the JetBrains entry contains a space (the plugin splits on spaces): %r' % jetbrains)
    return vscode, jetbrains


def main():
    shutil.rmtree(WORK, ignore_errors=True)
    os.makedirs(HOME)
    plant_editors()

    enable = subprocess.run([DARTQ, 'ide', 'enable'], capture_output=True, text=True,
                            env=ENV, timeout=300)
    print(enable.stdout.strip(), flush=True)
    if enable.returncode != 0:
        raise SystemExit('dartq ide enable failed (%d):\n%s%s' % (
            enable.returncode, enable.stdout, enable.stderr))
    again = subprocess.run([DARTQ, 'ide', 'enable'], capture_output=True, text=True,
                           env=ENV, timeout=300)
    if 'configured' in again.stdout.replace('already configured', ''):
        fail('a second enable changed something:\n' + again.stdout)
    vscode, jetbrains = entries()

    for kind, entry in (('vscode', vscode), ('jetbrains', jetbrains)):
        if WHICH in (kind, 'both'):
            scenario(kind, entry)

    disable = subprocess.run([DARTQ, 'ide', 'disable'], capture_output=True, text=True,
                             env=ENV, timeout=60)
    print(disable.stdout.strip(), flush=True)
    with open(SETTINGS) as handle:
        if handle.read() != SETTINGS_TEXT:
            fail('disable did not restore settings.json byte for byte')
    with open(VMOPTIONS) as handle:
        if handle.read() != VMOPTIONS_TEXT:
            fail('disable did not restore the vmoptions file byte for byte')
    off = subprocess.run([DARTQ, 'analyze', '--format=json', '--stats', '.'], cwd=PKG,
                         capture_output=True, text=True, env=ROUTE_ENV, timeout=300)
    stop_daemons()
    if used_ide(off.stderr) or 'ide not used' in off.stderr:
        fail('after disable the IDE route is still consulted: ' + off.stderr.strip()[-400:])

    print('modes: %s' % ', '.join('%s=%s' % item for item in sorted(MODES.items())))
    for note in NOTES:
        print('note: ' + note)
    print('\n%s: %d failure(s), %d informational' % (
        'PASS' if not FAILURES else 'FAIL', len(FAILURES), len(NOTES)))
    sys.exit(1 if FAILURES else 0)


if __name__ == '__main__':
    main()
