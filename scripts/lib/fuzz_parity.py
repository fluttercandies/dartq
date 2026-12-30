#!/usr/bin/env python3
"""Differential parity harness and random-edit fuzzer for `dartq analyze`
and `dartq test` against the official tools (scripts/fuzz-parity.sh is the
entry point; `--help` there documents the options).

A run copies a corpus into a scratch directory (or edits it in place with
`--in-place`, restoring every touched file at exit), then plays a scenario:
a list of steps, each a list of concrete file operations followed by one
check. A check runs dartq first — right after the edits, never waiting for
file-system events — then the oracle (`dart analyze --format=json`, or
`flutter test --machine` / `dart test -r json`) on the same tree with the
same SDK, and compares the two as deduplicated row sets plus exit codes:

  analyze  (severity, code, file, line, column, message)
  test     (outcome, suite, test name)

Oracle answers are cached under `--oracle-cache` keyed by the tree's
content hash (plus face, target and SDK), so a state seen before — a
revert, a replay, a shrink trial — never runs the oracle again.

Scenarios come from a file (`--scenario`) or from the seeded generator
(`--seed`, `--steps`). Every generated operation is concrete (full file
texts), so a scenario replays byte-for-byte. A divergent check is shrunk
to a short reproduction (fresh state per trial: a new scratch copy and a
new dartq cache root) and saved as a scenario file whose replay command
is printed.
"""

import argparse
import hashlib
import glob
import json
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

# Directories never hashed, walked or copied: VCS state, build outputs and
# pub's tool directory (its resolution files are tracked separately).
SKIP_DIRS = {".git", "build", ".dart_tool", ".idea", "Pods", ".gradle", "node_modules", ".symlinks"}
# The resolution artifacts `pub get` writes beside every pubspec.
PUB_ARTIFACTS = (
    "pubspec.lock",
    ".dart_tool/package_config.json",
    ".dart_tool/package_graph.json",
    ".dart_tool/pub/workspace_ref.json",
)
FZ_MARK = re.compile(r"(//|#) fz\b")
FZ_OFF = re.compile(r"^(\s*)(//|#) fz-off: (.*)$")


def log(message):
    print(message, flush=True)


def sha(data):
    return hashlib.sha256(data).hexdigest()


# -- the edited tree ---------------------------------------------------------


class Tree:
    """The corpus under edit: file access relative to its root, plus a
    journal of every touched path's original bytes (None: absent), which
    keys the content hash and restores an in-place run."""

    def __init__(self, root):
        self.root = os.path.realpath(root)
        self.journal = {}
        self.base = self._base_digest()

    def _walk(self, under=""):
        for top, dirs, files in os.walk(os.path.join(self.root, under)):
            dirs[:] = sorted(d for d in dirs if d not in SKIP_DIRS)
            for name in sorted(files):
                path = os.path.join(top, name)
                if os.path.isfile(path):
                    yield os.path.relpath(path, self.root)

    def _base_digest(self):
        digest = hashlib.sha256()
        for rel in self._walk():
            digest.update(rel.encode() + b"\0" + sha(self.read_bytes(rel)).encode() + b"\n")
        for rel in self.pub_artifacts():
            data = self.read_bytes(rel)
            digest.update(rel.encode() + b"\0" + (sha(data) if data is not None else "-").encode() + b"\n")
        return digest.hexdigest()

    def pub_artifacts(self):
        out = []
        for rel in self._walk():
            if os.path.basename(rel) == "pubspec.yaml":
                pkg = os.path.dirname(rel)
                out.extend(os.path.normpath(os.path.join(pkg, a)) for a in PUB_ARTIFACTS)
        return out

    def abs(self, rel):
        return os.path.join(self.root, rel)

    def read_bytes(self, rel):
        try:
            with open(self.abs(rel), "rb") as f:
                return f.read()
        except (FileNotFoundError, IsADirectoryError, NotADirectoryError):
            return None

    def read(self, rel):
        data = self.read_bytes(rel)
        return None if data is None else data.decode("utf-8", "replace")

    def exists(self, rel):
        return os.path.isfile(self.abs(rel))

    def remember(self, rel):
        if rel not in self.journal:
            self.journal[rel] = self.read_bytes(rel)

    def write(self, rel, text):
        self.remember(rel)
        path = self.abs(rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)

    def delete(self, rel):
        self.remember(rel)
        if os.path.isfile(self.abs(rel)):
            os.remove(self.abs(rel))

    def files(self, under="", suffix=".dart"):
        top = os.path.normpath(under) if under not in ("", ".") else ""
        if top and not os.path.isdir(self.abs(top)):
            return [top] if top.endswith(suffix) and self.exists(top) else []
        return [r for r in self._walk(top) if r.endswith(suffix)]

    def key(self, *extra):
        """The tree's content hash: the base digest plus the current state
        of every journaled path (all others are unchanged since the base)."""
        digest = hashlib.sha256(self.base.encode())
        for rel in sorted(self.journal):
            data = self.read_bytes(rel)
            digest.update(rel.encode() + b"\0" + (sha(data) if data is not None else "-").encode() + b"\n")
        for item in extra:
            digest.update(str(item).encode() + b"\n")
        return digest.hexdigest()

    def delta(self):
        """Every journaled path's current state: the tree as one write set."""
        return {rel: self.read(rel) for rel in sorted(self.journal) if self.read_bytes(rel) != self.journal[rel]}

    def restore(self):
        for rel, data in self.journal.items():
            path = self.abs(rel)
            if data is None:
                if os.path.isfile(path):
                    os.remove(path)
            else:
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "wb") as f:
                    f.write(data)
        self.journal.clear()


# -- processes ---------------------------------------------------------------


def run(cmd, cwd, env, timeout):
    """Runs one command in its own process group: (rc, stdout, stderr,
    seconds); a timeout kills the group and answers rc None."""
    started = time.monotonic()
    proc = subprocess.Popen(cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    try:
        out, err = proc.communicate(timeout=timeout)
        rc = proc.returncode
    except subprocess.TimeoutExpired:
        os.killpg(proc.pid, signal.SIGKILL)
        out, err = proc.communicate()
        rc = None
    return rc, out.decode("utf-8", "replace"), err.decode("utf-8", "replace"), time.monotonic() - started


def own_processes(marker):
    """Pids whose command line names `marker` (this run's private state
    root, or the shared plugin-host directory), except this process and its
    ancestors: the shell that launched the harness names the same
    `--plugin-hosts` path on its own command line, and stopping it ends the
    invoking step."""
    out = subprocess.run(["ps", "-ax", "-o", "pid=,ppid=,command="], capture_output=True, text=True).stdout
    parent, named = {}, []
    for line in out.splitlines():
        fields = line.split(None, 2)
        if len(fields) == 3 and fields[0].isdigit() and fields[1].isdigit():
            parent[int(fields[0])] = int(fields[1])
            if marker in fields[2]:
                named.append(int(fields[0]))
    ancestors = set()
    pid = os.getpid()
    while pid in parent and pid not in ancestors:
        ancestors.add(pid)
        pid = parent[pid]
    return [pid for pid in named if pid not in ancestors]


def stop_processes(marker):
    pids = own_processes(marker)
    for pid in pids:
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline and own_processes(marker):
        time.sleep(0.1)
    for pid in own_processes(marker):
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass


# -- faces -------------------------------------------------------------------


def is_flutter(tree):
    pubspec = tree.read("pubspec.yaml") or ""
    return re.search(r"^\s+sdk: flutter\s*$", pubspec, re.M) is not None


def analyze_rows(text, root):
    start = text.find("{")
    if start < 0:
        raise ValueError("no JSON document")
    doc = json.loads(text[start:])
    rows = set()
    for d in doc.get("diagnostics", []):
        loc = d["location"]
        file = os.path.realpath(loc["file"])
        rel = os.path.relpath(file, root) if file.startswith(root + os.sep) else loc["file"]
        pos = loc["range"]["start"]
        rows.add("\t".join((d["severity"], d["code"], rel, str(pos["line"]), str(pos["column"]), d["problemMessage"])))
    return sorted(rows)


def test_rows(text, root):
    suites, tests, rows = {}, {}, set()
    for line in text.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            event = json.loads(line)
        except ValueError:
            continue
        kind = event.get("type")
        if kind == "suite":
            suite = event["suite"]
            path = suite.get("path") or "?"
            path = os.path.realpath(path if os.path.isabs(path) else os.path.join(root, path))
            suites[suite["id"]] = os.path.relpath(path, root) if path.startswith(root + os.sep) else path
        elif kind == "testStart":
            test = event["test"]
            tests[test["id"]] = (test.get("name", "?"), test.get("suiteID"))
        elif kind == "testDone" and not event.get("hidden"):
            name, suite_id = tests.get(event.get("testID"), ("?", None))
            if not name.startswith("loading "):
                outcome = "skipped" if event.get("skipped") else event.get("result", "?")
                rows.add("\t".join((outcome, suites.get(suite_id, "?"), name)))
    return sorted(rows)


VERDICT = re.compile(r"^\S+ → (\w+)", re.M)
TREE_EVENT = re.compile(r"tree (restored from its event history|walked \(([^;)]*))")
LIBRARY_EVENT = re.compile(r"library cache (hit|miss|saved|not saved|off)(?: for this tree)?(?: \((?:\d+ new of \d+ entries|\d+ libraries)\))?(?: \(([^();]*?)(?: \(|;|\)|$))?")


class Faces:
    """The two sides of one check, with the run's private environment."""

    def __init__(self, args, state, tree):
        self.args = args
        self.state = state
        self.tree = tree
        self.flutter = is_flutter(tree)
        sdk_bin = os.path.join(args.sdk, "bin")
        env = dict(os.environ)
        env["PATH"] = sdk_bin + os.pathsep + env.get("PATH", "")
        env["XDG_CACHE_HOME"] = os.path.join(state, "xdg")
        env["DARTQ_CACHE_DIR"] = os.path.join(state, "test-cache")
        env["DARTQ_DART"] = os.path.join(sdk_bin, "dart")
        if args.flutter:
            env["PATH"] = os.path.dirname(args.flutter) + os.pathsep + env["PATH"]
            env["DARTQ_FLUTTER"] = args.flutter
        if args.face == "analyze" and args.library_cache:
            # The daemon-absent steps exercise the library cache: the
            # answered-turn record would answer an unchanged tree first.
            env["DARTQ_LIBRARY_CACHE"] = "1"
            env["DARTQ_ANSWER_RECORD"] = "0"
        self.env = env
        self.dart = os.path.join(sdk_bin, "dart")
        self.dartq = os.path.join(state, "bin", "dartq")

    def commands(self, target):
        if self.args.face == "analyze":
            return (
                [self.dartq, "analyze", "--format", "json", "--stats", target],
                [self.dart, "analyze", "--format=json", target],
            )
        aim = [] if target == "." else [target]
        if self.flutter:
            return (
                [self.dartq, "test", "--flutter", "--machine", "--stats=verbose", *aim],
                [self.args.flutter or "flutter", "test", "--machine", *aim],
            )
        return (
            [self.dartq, "test", "-r", "json", "--stats=verbose", *aim],
            [self.dart, "test", "-r", "json", *aim],
        )

    def rows(self, text):
        return (analyze_rows if self.args.face == "analyze" else test_rows)(text, self.tree.root)

    def pub_get(self):
        tool = [self.args.flutter or "flutter"] if self.flutter else [self.dart]
        rc, out, err, _ = run([*tool, "pub", "get", "--offline"], self.tree.root, self.env, 600)
        if rc != 0:
            rc, out, err, _ = run([*tool, "pub", "get"], self.tree.root, self.env, 600)
        return rc, (out + err)[-2000:]


class OracleCache:
    def __init__(self, root):
        self.root = root
        os.makedirs(root, exist_ok=True)
        self.hits = self.misses = 0

    def path(self, key):
        return os.path.join(self.root, key[:2], key + ".json")

    def get(self, key):
        try:
            with open(self.path(key), encoding="utf-8") as f:
                entry = json.load(f)
            self.hits += 1
            return entry
        except (FileNotFoundError, ValueError):
            return None

    def put(self, key, entry):
        path = self.path(key)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        tmp = path + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(entry, f)
        os.replace(tmp, path)
        self.misses += 1


# -- operations --------------------------------------------------------------


def apply_ops(tree, faces, ops, notes):
    """Applies one step's operations in order. An operation whose input is
    gone (a shrunk scenario dropped the step that made it) is skipped."""
    for op in ops:
        kind = op["op"]
        if kind == "write":
            tree.write(op["path"], op["text"])
        elif kind == "delete":
            if tree.exists(op["path"]):
                tree.delete(op["path"])
        elif kind == "move":
            text = tree.read(op["from"])
            if text is not None:
                tree.delete(op["from"])
                tree.write(op["to"], text)
        elif kind == "pub_get":
            for rel in tree.pub_artifacts():
                tree.remember(rel)
            rc, tail = faces.pub_get()
            if rc != 0:
                notes.append("pub get failed: " + tail.strip().splitlines()[-1] if tail.strip() else "pub get failed")
        elif kind == "kill_residents":
            stop_processes(faces.state)
        else:
            raise SystemExit("fuzz-parity: unknown operation %r" % kind)


# -- packages outside the tree ------------------------------------------------

# What the analyzer reads but no edit of the tree announces: a package in a
# pub cache (a path dependency into `<state>/.pub-cache`, which dartq
# takes for the pub cache by its name) and one in a directory beside the
# copy. Paths are relative to the copy's root; `pinned_edit` and
# `outside_edit` edit them in place.
EXTERNAL = (("fzdep", "../.pub-cache/hosted/pub.dev/fzdep-1.0.0"), ("fzout", "../outside/fzout"))


def add_external(root, target):
    """Writes the `EXTERNAL` packages beside the copy at `root` and makes
    the pubspec governing `target` depend on them, with a library that
    uses what their edits move."""
    pubspec = os.path.join(target, "pubspec.yaml") if target not in ("", ".") else "pubspec.yaml"
    if not os.path.isfile(os.path.join(root, pubspec)):
        pubspec = "pubspec.yaml"
    text = open(os.path.join(root, pubspec)).read()
    members = re.search(r"^workspace:\n((?:\s+- .*\n?)+)", text, re.M)
    if members:
        pubspec = os.path.join(members.group(1).split("- ", 1)[1].split()[0], "pubspec.yaml")
        text = open(os.path.join(root, pubspec)).read()
    sdk = re.search(r"^\s+sdk: (\S+)", text, re.M)
    package = os.path.dirname(os.path.join(root, pubspec))
    deps = []
    for name, rel in EXTERNAL:
        top = os.path.normpath(os.path.join(root, rel))
        os.makedirs(os.path.join(top, "lib", "src"), exist_ok=True)
        with open(os.path.join(top, "pubspec.yaml"), "w") as f:
            f.write("name: %s\nenvironment:\n  sdk: %s\n" % (name, sdk.group(1) if sdk else "^3.5.0"))
        with open(os.path.join(top, "lib", name + ".dart"), "w") as f:
            f.write("export 'src/more.dart';\nint %s() => 1;\nint %sGone = 1;\n" % (name, name))
        with open(os.path.join(top, "lib", "src", "more.dart"), "w") as f:
            f.write("int %sMore() => 1;\n" % name)
        deps.append("  %s:\n    path: %s" % (name, os.path.relpath(top, package)))
    if re.search(r"^dependencies:\s*$", text, re.M):
        text = re.sub(r"^dependencies:\s*$", lambda m: m.group(0) + "\n" + "\n".join(deps), text, count=1, flags=re.M)
    else:
        text = text.rstrip("\n") + "\ndependencies:\n" + "\n".join(deps) + "\n"
    with open(os.path.join(root, pubspec), "w") as f:
        f.write(text)
    uses = " + ".join("%s() + %sGone + %sMore()" % (name, name, name) for name, _ in EXTERNAL)
    imports = "".join("import 'package:%s/%s.dart';\n" % (name, name) for name, _ in EXTERNAL)
    with open(os.path.join(package, "lib", "fz_external.dart"), "w") as f:
        f.write("%sint useExternal() => %s;\n" % (imports, uses))


# -- the generator -----------------------------------------------------------

TOP_FN = re.compile(r"^(?!class |import |export |part |library |typedef |enum |extension |mixin |abstract |final class |sealed |base )([A-Za-z_][\w<>?, ]*?) ([a-z_]\w*)\(([^)]*)\)( async)? (\{|=>)")
CLASS_OPEN = re.compile(r"^(abstract |final |sealed |base )*class \w+.*\{\s*$")
BLOCK_OPEN = re.compile(r"^(\s+)\S.*\)( async)? \{\s*$")
VAR_DECL = re.compile(r"\b(?:var|final|int|String) ([a-zA-Z_]\w*) =")
LINT_POOL = ["avoid_print", "prefer_single_quotes", "unnecessary_new", "prefer_final_locals", "camel_case_types", "always_declare_return_types", "annotate_overrides", "no_leading_underscores_for_local_identifiers"]
ERROR_CODES = ["unused_import", "unused_local_variable", "dead_code", "undefined_identifier", "unused_element", "prefer_final_locals", "no_foo", "invalid_assignment"]
SEVERITIES = ["ignore", "info", "warning", "error"]
EXTRA_DEPS = ["collection: ^1.19.0", "path: ^1.9.0", "meta: ^1.16.0"]


def indent_of(line):
    return len(line) - len(line.lstrip(" "))


def yaml_block(lines, keys):
    """[start, end) of the children of the block at key path `keys`, its
    child indent, or the depth reached and the insertion point when a key
    is missing: (found, start, end, indent, depth)."""
    start, end, ind = 0, len(lines), 0
    for depth, key in enumerate(keys):
        hit = None
        for i in range(start, end):
            if indent_of(lines[i]) == ind and re.match(r"^\s*%s:\s*(#.*)?$" % re.escape(key), lines[i]):
                hit = i
                break
        if hit is None:
            ins = end
            while ins > start and lines[ins - 1].strip() == "":
                ins -= 1
            return False, start, ins, ind, depth
        j = hit + 1
        child = None
        while j < end and (not lines[j].strip() or lines[j].lstrip().startswith("#") or indent_of(lines[j]) > ind):
            if lines[j].strip() and not lines[j].lstrip().startswith("#") and child is None:
                child = indent_of(lines[j])
            j += 1
        start, end, ind = hit + 1, j, child if child is not None else ind + 2
    return True, start, end, ind, len(keys)


def yaml_add(text, keys, item):
    """Inserts `item` (unindented, `# fz`-marked) as the first child of the
    block at `keys`, creating missing blocks at the end of their parent."""
    lines = text.split("\n")
    found, start, end, ind, depth = yaml_block(lines, keys)
    if found:
        lines[start:start] = [" " * ind + item]
    else:
        new = []
        for k in keys[depth:]:
            new.append(" " * ind + k + ":")
            ind += 2
        new.append(" " * ind + item)
        lines[end:end] = new
    return "\n".join(lines)


def yaml_children(text, keys):
    lines = text.split("\n")
    found, start, end, ind, _ = yaml_block(lines, keys)
    if not found:
        return []
    return [i for i in range(start, end) if lines[i].strip() and not lines[i].lstrip().startswith("#") and indent_of(lines[i]) == ind]


class Generator:
    """Seeded generator of concrete steps over the current tree."""

    def __init__(self, rng, tree, args, external=False):
        self.rng = rng
        self.tree = tree
        self.args = args
        self.external = external
        self.face = args.face
        self.target = args.target
        self.counter = 0
        kinds = ANALYZE_KINDS if self.face == "analyze" else TEST_KINDS
        allowed = set(args.ops.split(",")) if args.ops else None
        if self.face == "analyze" and args.cold:
            # A checkout returns the tree to a state an earlier step left:
            # the branch switch the library cache answers from its entries.
            kinds = {**kinds, "checkout": 6}
        self.kinds = {k: w for k, w in kinds.items() if allowed is None or k in allowed}
        self.history = []
        if not self.kinds:
            raise SystemExit("fuzz-parity: --ops leaves no operation kind")

    def uid(self):
        self.counter += 1
        return "%d%s" % (self.counter, "".join(self.rng.choice("abcdefghjk") for _ in range(2)))

    def pick(self, items):
        return self.rng.choice(items) if items else None

    def scope_files(self, suffix=".dart"):
        files = self.tree.files(self.target, suffix)
        plugins = self.plugin_dirs()
        return [f for f in files if not any(f.startswith(p + os.sep) for p in plugins)]

    def dart_files(self, part_files=True):
        out = []
        for rel in self.scope_files():
            text = self.tree.read(rel) or ""
            if part_files or not re.search(r"^part of ", text, re.M):
                out.append(rel)
        return out

    def plugin_dirs(self):
        text = self.tree.read("analysis_options.yaml") or ""
        return [os.path.normpath(p) for p in re.findall(r"^\s+path:\s*(\S+)", text, re.M)]

    def options_files(self):
        files = [f for f in self.tree.files(self.target, "analysis_options.yaml")]
        if self.tree.exists("analysis_options.yaml") and "analysis_options.yaml" not in files:
            files.append("analysis_options.yaml")
        plugins = self.plugin_dirs()
        return [f for f in files if not any(f.startswith(p + os.sep) for p in plugins)]

    def pubspecs(self):
        plugins = self.plugin_dirs()
        return [f for f in self.tree.files(self.target, "pubspec.yaml") if not any(f.startswith(p + os.sep) for p in plugins)]

    def write(self, rel, lines_or_text):
        text = lines_or_text if isinstance(lines_or_text, str) else "\n".join(lines_or_text)
        return {"op": "write", "path": rel, "text": text}

    def step(self, apply):
        """One step (see `draw`); with probability --cold its ask finds no
        resident: the step ends by stopping the residents, so dartq answers
        from a fresh daemon — the library cache's path."""
        step = self.draw(apply)
        if self.face == "analyze" and self.args.cold and self.rng.random() < self.args.cold:
            kill = [{"op": "kill_residents"}]
            apply(kill)
            step = {**step, "kind": "cold:" + step["kind"], "ops": step["ops"] + kill}
            # A cold ask's tree is one the library cache keeps entries of.
            self.history.append({rel: self.tree.read(rel) for rel in self.tree.journal})
        return step

    def draw(self, apply):
        """One step: draws a kind, generates its operations against the
        current tree and applies them through `apply` — a mixed step part by
        part, so each later part sees the earlier parts' writes."""
        kinds = list(self.kinds)
        for _ in range(50):
            kind = self.rng.choices(kinds, [self.kinds[k] for k in kinds])[0]
            if kind == "mixed":
                pool = [k for k in kinds if k not in ("mixed", "kill_residents", "rerun")]
                ops, parts = [], []
                for _ in range(self.rng.randint(2, 4)):
                    sub = self.rng.choices(pool, [self.kinds[k] for k in pool])[0]
                    made = self.make(sub)
                    if made:
                        apply(made)
                        ops.extend(made)
                        parts.append(sub)
                if ops:
                    return {"kind": "mixed:" + "+".join(parts), "ops": ops, **self.aim()}
                continue
            ops = self.make(kind)
            if ops is not None:
                apply(ops)
                return {"kind": kind, "ops": ops, **self.aim()}
        return {"kind": "rerun", "ops": [], **self.aim()}

    def aim(self):
        if self.face != "test" or self.rng.random() < 0.6:
            return {}
        suites = [f for f in self.tree.files("test", "_test.dart") if self.tree.exists(f)]
        return {"target": self.pick(suites)} if suites else {}

    def make(self, kind):
        return getattr(self, "op_" + kind)()

    # ---- shared text edits ----

    def op_rerun(self):
        return []

    def op_kill_residents(self):
        return [{"op": "kill_residents"}]

    def op_checkout(self):
        """Writes the tree back to the state an earlier cold step left."""
        if not self.history:
            return None
        past = self.pick(self.history)
        ops = []
        for rel in sorted(set(self.tree.journal) | set(past)):
            if rel in past:
                want = past[rel]
            else:
                original = self.tree.journal[rel]
                want = None if original is None else original.decode("utf-8", "replace")
            if want == self.tree.read(rel):
                continue
            ops.append({"op": "delete", "path": rel} if want is None else self.write(rel, want))
        return ops or None

    def op_revert_fz(self):
        """Drops one fz-marked line or restores one fz-off line: only files
        this run wrote carry them."""
        cands = []
        for rel in sorted(self.tree.journal):
            text = self.tree.read(rel) if rel.endswith((".dart", ".yaml", ".txt")) else None
            if text and "fz" in text:
                lines = text.split("\n")
                cands.extend((rel, i) for i, l in enumerate(lines) if FZ_MARK.search(l) or FZ_OFF.match(l))
        if not cands:
            return None
        rel, i = self.pick(cands)
        lines = self.tree.read(rel).split("\n")
        off = FZ_OFF.match(lines[i])
        if off:
            lines[i] = off.group(1) + off.group(3)
        else:
            del lines[i]
        return [self.write(rel, lines)]

    def op_revert_file(self):
        changed = [rel for rel in self.tree.journal if self.tree.read_bytes(rel) != self.tree.journal[rel] and ".dart_tool" not in rel and not rel.endswith("pubspec.lock")]
        rel = self.pick(sorted(changed))
        if rel is None:
            return None
        data = self.tree.journal[rel]
        return [{"op": "delete", "path": rel}] if data is None else [self.write(rel, data.decode("utf-8", "replace"))]

    # ---- analyze kinds ----

    def op_body(self):
        rel = self.pick(self.dart_files())
        if rel is None:
            return None
        lines = self.tree.read(rel).split("\n")
        spots = [i for i, l in enumerate(lines) if BLOCK_OPEN.match(l)]
        if not spots:
            return None
        i = self.pick(spots)
        pad = " " * (indent_of(lines[i]) + 2)
        u = self.uid()
        stmt = self.pick([
            "final fz%s = %d;" % (u, self.rng.randint(0, 99)),
            "var foo%s = 0;" % u,
            "print('fz%s');" % u,
            "undefinedFz%s();" % u,
            "final fz%s = 'a' + 1;" % u,
            "if (false) { print('dead'); }",
        ])
        lines.insert(i + 1, pad + stmt + "  // fz")
        return [self.write(rel, lines)]

    def op_api_add(self):
        rel = self.pick(self.dart_files(part_files=True))
        if rel is None:
            return None
        lines = self.tree.read(rel).split("\n")
        u = self.uid()
        classes = [i for i, l in enumerate(lines) if CLASS_OPEN.match(l)]
        if classes and self.rng.random() < 0.5:
            i = self.pick(classes)
            member = self.pick(["int fzMember%s() => 0;" % u, "String get fzGetter%s => '';" % u, "void fzVoid%s(int x) {}" % u])
            lines.insert(i + 1, "  " + member + "  // fz")
        else:
            decl = self.pick(["int fzApi%s(int x) => x + 1;" % u, "class FzApi%s {}" % u, "var fooApi%s = %d;" % (u, self.rng.randint(0, 9))])
            lines.append(decl + "  // fz")
        return [self.write(rel, lines)]

    def op_api_change(self):
        cands = []
        for rel in self.dart_files():
            for i, l in enumerate(self.tree.read(rel).split("\n")):
                if TOP_FN.match(l):
                    cands.append((rel, i))
        if not cands:
            return None
        rel, i = self.pick(cands)
        lines = self.tree.read(rel).split("\n")
        m = TOP_FN.match(lines[i])
        params = m.group(3)
        how = self.rng.random()
        if how < 0.4:
            extra = "int fzP%s" % self.uid()
            new_params = extra if not params.strip() else (params + ", " + extra if not params.rstrip().endswith("}") else params)
            lines[i] = lines[i][: m.start(3)] + new_params + lines[i][m.end(3) :]
        elif how < 0.7:
            lines[i] = lines[i][: m.start(2)] + m.group(2) + "Fz" + lines[i][m.end(2) :]
        else:
            ret = m.group(1)
            lines[i] = lines[i][: m.start(1)] + ("dynamic" if ret != "dynamic" else "Object?") + lines[i][m.end(1) :]
        return [self.write(rel, lines)]

    def op_api_remove(self):
        cands = []
        for rel in self.dart_files():
            lines = self.tree.read(rel).split("\n")
            for i, l in enumerate(lines):
                if TOP_FN.match(l) or CLASS_OPEN.match(l):
                    cands.append((rel, i))
                elif re.match(r"^  (int|String|void|bool|double) \w+.*(;|\{\})\s*(//.*)?$", l):
                    cands.append((rel, i))
        if not cands:
            return None
        rel, i = self.pick(cands)
        lines = self.tree.read(rel).split("\n")
        j = i + 1
        if lines[i].rstrip().endswith("{"):
            while j < len(lines) and lines[j] != "}":
                j += 1
            j += 1
        del lines[i:j]
        return [self.write(rel, lines)]

    def op_syntax(self):
        rel = self.pick(self.dart_files())
        if rel is None:
            return None
        lines = self.tree.read(rel).split("\n")
        semis = [i for i, l in enumerate(lines) if l.rstrip().endswith(";") and not l.startswith(("import", "export", "part"))]
        if semis and self.rng.random() < 0.5:
            i = self.pick(semis)
            lines[i] = lines[i].rstrip()[:-1]
        else:
            lines.append("int fzBroken%s( {  // fz" % self.uid())
        return [self.write(rel, lines)]

    def library_names(self, rel):
        return [m.group(2) for m in map(TOP_FN.match, (self.tree.read(rel) or "").split("\n")) if m]

    def op_file_add(self):
        rel = self.pick(self.dart_files(part_files=False))
        if rel is None:
            return None
        u = self.uid()
        new = os.path.join(os.path.dirname(rel), "fz_%s.dart" % u)
        names = self.library_names(rel)
        body = ["import '%s';" % os.path.basename(rel), ""] if names or self.rng.random() < 0.5 else []
        if names:
            body.append("final fz%sRef = %s;" % (u, self.pick(names)))
        body += ["var foo%s = 1;" % u, "int fz%s(int x) => x;" % u, ""]
        ops = [self.write(new, body)]
        if self.rng.random() < 0.5:
            # An importer gains the new library in the same step.
            importer = self.pick([f for f in self.dart_files(part_files=False) if os.path.dirname(f) == os.path.dirname(rel)])
            if importer:
                lines = self.tree.read(importer).split("\n")
                lines.insert(0, "import '%s';  // fz" % os.path.basename(new))
                ops.append(self.write(importer, lines))
        return ops

    def op_file_delete(self):
        rel = self.pick(self.dart_files())
        return None if rel is None else [{"op": "delete", "path": rel}]

    def op_file_rename(self):
        rel = self.pick(self.dart_files())
        if rel is None:
            return None
        to = rel[: -len(".dart")] + "_fz%s.dart" % self.uid()
        ops = [{"op": "move", "from": rel, "to": to}]
        if self.rng.random() < 0.5:
            # The refactoring rename: importers in the same directory follow.
            old, new = os.path.basename(rel), os.path.basename(to)
            for other in self.dart_files():
                if other != rel and os.path.dirname(other) == os.path.dirname(rel):
                    text = self.tree.read(other)
                    if "'%s'" % old in text:
                        ops.append(self.write(other, text.replace("'%s'" % old, "'%s'" % new)))
        return ops

    def op_part(self):
        rel = self.pick(self.dart_files(part_files=False))
        if rel is None:
            return None
        u = self.uid()
        part = rel[: -len(".dart")] + "_p%s.dart" % u
        lines = self.tree.read(rel).split("\n")
        directives = [i for i, l in enumerate(lines) if l.startswith(("import ", "export ", "library", "part "))]
        at = directives[-1] + 1 if directives else 0
        ops = []
        mode = self.rng.random()
        if mode < 0.8:
            lines.insert(at, "part '%s';  // fz" % os.path.basename(part))
            ops.append(self.write(rel, lines))
        if mode > 0.2:
            ops.append(self.write(part, ["part of '%s';" % os.path.basename(rel), "", "var fooPart%s = 1;" % u, "int fzPart%s() => 0;" % u, ""]))
        return ops

    def op_import(self):
        rel = self.pick(self.dart_files(part_files=False))
        if rel is None:
            return None
        lines = self.tree.read(rel).split("\n")
        imports = [i for i, l in enumerate(lines) if l.startswith("import ") and "fz" not in l]
        if imports and self.rng.random() < 0.4:
            i = self.pick(imports)
            lines[i] = "// fz-off: " + lines[i]
        else:
            siblings = [os.path.basename(f) for f in self.dart_files(part_files=False) if os.path.dirname(f) == os.path.dirname(rel) and f != rel]
            uri = self.pick(["dart:collection", "dart:async", "missing_fz%s.dart" % self.uid()] + siblings)
            lines.insert(0, "import '%s';  // fz" % uri)
        return [self.write(rel, lines)]

    def op_options(self):
        rel = self.pick(self.options_files())
        if rel is None:
            return None
        text = self.tree.read(rel)
        pkg = os.path.dirname(rel)
        how = self.rng.random()
        if how < 0.3:
            rules = yaml_children(text, ["linter", "rules"])
            lines = text.split("\n")
            if rules and self.rng.random() < 0.3:
                i = self.pick(rules)
                lines[i] = " " * indent_of(lines[i]) + "# fz-off: " + lines[i].lstrip()
                return [self.write(rel, lines)]
            listed = not rules or lines[rules[0]].lstrip().startswith("- ")
            lint = self.pick(LINT_POOL)
            item = ("- %s # fz" % lint) if listed else ("%s: %s # fz" % (lint, self.pick(["true", "false"])))
            return [self.write(rel, yaml_add(text, ["linter", "rules"], item))]
        if how < 0.6:
            item = "%s: %s # fz" % (self.pick(ERROR_CODES), self.pick(SEVERITIES))
            return [self.write(rel, yaml_add(text, ["analyzer", "errors"], item))]
        if how < 0.8:
            files = [os.path.relpath(f, pkg) if pkg else f for f in self.dart_files() if not pkg or f.startswith(pkg + os.sep)]
            pattern = self.pick(files + ["lib/**/fz_*.dart", "**/*_p*.dart"]) if files else "lib/**/fz_*.dart"
            return [self.write(rel, yaml_add(text, ["analyzer", "exclude"], "- %s # fz" % pattern))]
        lines = text.split("\n")
        inc = [i for i, l in enumerate(lines) if l.startswith("include:")]
        if inc:
            lines[inc[0]] = "# fz-off: " + lines[inc[0]]
            return [self.write(rel, lines)]
        plugins = re.findall(r"^  (\w+):\s*$", text.split("plugins:", 1)[1], re.M) if "\nplugins:" in "\n" + text else []
        if plugins:
            item = "%s: %s # fz" % (self.pick(["no_foo", "listed", "foo_has_bar"]), self.pick(SEVERITIES))
            return [self.write(rel, yaml_add(text, ["plugins", plugins[0], "diagnostics"], item))]
        return None

    def op_pubspec(self):
        rel = self.pick(self.pubspecs())
        if rel is None:
            return None
        text = self.tree.read(rel)
        lines = text.split("\n")
        res = [i for i, l in enumerate(lines) if l.startswith("resolution:")]
        how = self.rng.random()
        if res and how < 0.2:
            lines[res[0]] = "# fz-off: " + lines[res[0]]
            out = [self.write(rel, lines)]
        elif how < 0.4:
            deps = yaml_children(text, ["dependencies"])
            deps = [i for i in deps if "sdk:" not in lines[i] and not lines[i].strip().endswith(":")]
            if not deps:
                return None
            i = self.pick(deps)
            lines[i] = " " * indent_of(lines[i]) + "# fz-off: " + lines[i].lstrip()
            out = [self.write(rel, lines)]
        else:
            out = [self.write(rel, yaml_add(text, [self.pick(["dependencies", "dev_dependencies"])], self.pick(EXTRA_DEPS) + " # fz"))]
        if self.rng.random() < 0.7:
            out.append({"op": "pub_get"})
        return out

    def op_pub_get(self):
        return [{"op": "pub_get"}]

    def op_pinned_edit(self):
        return self.external_edit(EXTERNAL[0])

    def op_outside_edit(self):
        return self.external_edit(EXTERNAL[1])

    def external_edit(self, package):
        """Edits a package outside the copy in place (see `EXTERNAL`): its
        library rewritten — return type, a declaration and an export
        coming and going — or its helper file rewritten or removed."""
        if not self.external:
            return None
        name, rel = package
        more = rel + "/lib/src/more.dart"
        if self.rng.random() < 0.3:
            if self.tree.exists(more) and self.rng.random() < 0.4:
                return [{"op": "delete", "path": more}]
            ret, value = self.pick([("int", "%d" % self.rng.randint(0, 9)), ("String", "'m'"), ("num", "1.5")])
            return [self.write(more, "%s %sMore() => %s;\n" % (ret, name, value))]
        ret, value = self.pick([("int", "%d" % self.rng.randint(0, 9)), ("String", "'s'"), ("num", "2"), ("int", "'s'")])
        lines = []
        if self.rng.random() < 0.8:
            lines.append("export 'src/more.dart';")
        lines.append("%s %s() => %s;" % (ret, name, value))
        if self.rng.random() < 0.7:
            lines.append("int %sGone = %d;" % (name, self.rng.randint(0, 9)))
        return [self.write(rel + "/lib/%s.dart" % name, "\n".join(lines) + "\n")]

    def op_plugin_source(self):
        for plugin in self.plugin_dirs():
            files = [f for f in self.tree.files(plugin) if f.endswith(".dart")]
            for rel in files:
                text = self.tree.read(rel)
                codes = list(re.finditer(r"LintCode\('(\w+)', '([^']*)'\)", text))
                if codes:
                    m = self.pick(codes)
                    message = m.group(2).split(" (v")[0] + (" (v%s)" % self.uid() if self.rng.random() < 0.7 else "")
                    return [self.write(rel, text[: m.start(2)] + message + text[m.end(2) :])]
                return [self.write(rel, text + "\n// fz %s\n" % self.uid())]
        return None

    def op_plugin_input(self):
        inputs = [f for f in self.tree.files(self.target, "listed.txt")]
        rel = self.pick(inputs)
        if rel is None:
            return None
        names = sorted({n for f in self.dart_files() for n in VAR_DECL.findall(self.tree.read(f) or "")})
        current = [l for l in (self.tree.read(rel) or "").split("\n") if l.strip()]
        if current and self.rng.random() < 0.4:
            current.remove(self.pick(current))
        elif names:
            current.append(self.pick(names))
        return [self.write(rel, "\n".join(current) + "\n")]

    # ---- test kinds ----

    def test_files(self):
        return [f for f in self.tree.files("test", "_test.dart")]

    def main_end(self, lines):
        ends = [i for i, l in enumerate(lines) if l == "}"]
        mains = [i for i, l in enumerate(lines) if l.startswith("void main(")]
        if not mains:
            return None
        after = [i for i in ends if i > mains[0]]
        return after[0] if after else None

    def op_test_add(self):
        rel = self.pick(self.test_files())
        if rel is None:
            return None
        lines = self.tree.read(rel).split("\n")
        end = self.main_end(lines)
        if end is None:
            return None
        u = self.uid()
        n = self.rng.randint(0, 9)
        text = "\n".join(lines)
        choices = [
            "  test('fz %s', () => expect(%d + 1, %d));  // fz" % (u, n, n + 1),
            "  test('fz %s', () => expect(%d, %d));  // fz" % (u, n, n + 1),
            "  test('fz %s', () {}, skip: true);  // fz" % u,
            "  group('fzg %s', () { test('inner', () => expect(1, 1)); test('inner red', () => expect(1, %d)); });  // fz" % (u, self.rng.randint(1, 2)),
        ]
        if "net.dart" in text:
            a, b = self.rng.randint(0, 5), self.rng.randint(0, 5)
            choices.append("  test('fz %s', () => expect(add(%d, %d), %d));  // fz" % (u, a, b, a + b))
        ops = []
        if self.rng.random() < 0.3:
            # A fixture-reading test: its outcome moves with the fixture.
            fixture = "test/fixtures/fz.txt"
            if not self.tree.exists(fixture):
                ops.append(self.write(fixture, "v1\n"))
            choices = ["  test('fz %s', () => expect(File('%s').readAsStringSync().trim(), 'v%d'));  // fz" % (u, fixture, self.rng.randint(1, 2))]
            if "import 'dart:io';" not in text:
                lines.insert(0, "import 'dart:io';  // fz")
                end += 1
        lines.insert(end, self.pick(choices))
        ops.append(self.write(rel, lines))
        return ops

    def op_test_rename(self):
        cands = []
        for rel in self.test_files():
            for i, l in enumerate(self.tree.read(rel).split("\n")):
                if re.search(r"\b(test|testWidgets|group)\('", l):
                    cands.append((rel, i))
        if not cands:
            return None
        rel, i = self.pick(cands)
        lines = self.tree.read(rel).split("\n")
        lines[i] = re.sub(r"\b(test|testWidgets|group)\('([^']*)'", lambda m: "%s('%s r%s'" % (m.group(1), m.group(2), self.uid()), lines[i], count=1)
        return [self.write(rel, lines)]

    def op_lib_edit(self):
        files = [f for f in self.tree.files("lib") + self.tree.files("support") + self.tree.files("test") if not f.endswith("_test.dart")]
        rel = self.pick(files)
        if rel is None:
            return None
        text = self.tree.read(rel)
        if "=> a + b;" in text or "=> a - b;" in text or "=> a + b + 1;" in text:
            body = self.pick(["a + b", "b + a", "a - b", "a + b + 1"])
            text = re.sub(r"=> (a \+ b|b \+ a|a - b|a \+ b \+ 1);", "=> %s;" % body, text)
        else:
            text += "\nint fzLib%s() => %d;  // fz\n" % (self.uid(), self.rng.randint(0, 9))
        return [self.write(rel, text)]

    def op_fixture(self):
        return [self.write("test/fixtures/fz.txt", "v%d\n" % self.rng.randint(1, 2))]

    def op_suite_add(self):
        u = self.uid()
        flutter = "flutter_test" in (self.tree.read("pubspec.yaml") or "")
        pkg = re.search(r"^name: (\S+)", self.tree.read("pubspec.yaml") or "", re.M).group(1)
        imp = "package:flutter_test/flutter_test.dart" if flutter else "package:test/test.dart"
        body = ["import '%s';" % imp]
        if self.tree.exists("lib/net.dart"):
            body.append("import 'package:%s/net.dart';" % pkg)
        body += ["", "void main() {"]
        for k in range(self.rng.randint(1, 3)):
            good = self.rng.random() < 0.7
            if self.tree.exists("lib/net.dart") and self.rng.random() < 0.5:
                body.append("  test('t%d', () => expect(add(%d, 1), %d));" % (k, k, k + 1 if good else k))
            else:
                body.append("  test('t%d', () => expect(%d, %d));" % (k, k, k if good else k + 1))
        body += ["}", ""]
        return [self.write("test/fz_%s_test.dart" % u, body)]

    def op_suite_delete(self):
        files = self.test_files()
        created = [f for f in files if os.path.basename(f).startswith("fz_")]
        rel = self.pick(created if created and self.rng.random() < 0.7 else files)
        return None if rel is None else [{"op": "delete", "path": rel}]

    def op_compile_error(self):
        rel = self.pick(self.test_files())
        if rel is None:
            return None
        lines = self.tree.read(rel).split("\n")
        end = self.main_end(lines)
        if end is None:
            return None
        lines.insert(end, "  int fzBroken = 'x';  // fz")
        return [self.write(rel, lines)]


ANALYZE_KINDS = {
    "body": 10, "api_add": 6, "api_change": 6, "api_remove": 4, "syntax": 4,
    "file_add": 5, "file_delete": 3, "file_rename": 3, "part": 4, "import": 5,
    "options": 6, "pubspec": 3, "pub_get": 1, "plugin_source": 1, "plugin_input": 3,
    "revert_fz": 10, "revert_file": 6, "mixed": 8, "rerun": 2, "kill_residents": 1,
    "pinned_edit": 4, "outside_edit": 3,
}
TEST_KINDS = {
    "test_add": 8, "test_rename": 3, "lib_edit": 6, "fixture": 4, "suite_add": 3,
    "suite_delete": 2, "compile_error": 2, "revert_fz": 8, "revert_file": 5,
    "mixed": 4, "rerun": 3, "kill_residents": 1,
}


# -- a session: one fresh state, one scenario played -----------------------


class Session:
    """One fresh playing state: a scratch copy of the corpus (or the corpus
    itself in place), a private dartq state root, a copied dartq binary
    whose path names that root (so stopping this run's processes never
    touches another dartq)."""

    def __init__(self, args, cache, label):
        self.args = args
        self.cache = cache
        # A short prefix keeps the daemon socket path under SUN_LEN.
        self.state = tempfile.mkdtemp(prefix="fzp-%s-" % label[:10], dir=args.scratch)
        os.makedirs(os.path.join(self.state, "bin"))
        if args.plugin_hosts:
            os.makedirs(os.path.join(self.state, "xdg", "dartq"))
            os.symlink(args.plugin_hosts, os.path.join(self.state, "xdg", "dartq", "plugin-host"))
        shutil.copy2(args.dartq, os.path.join(self.state, "bin", "dartq"))
        if args.in_place:
            root = args.corpus
        else:
            root = os.path.join(self.state, "ws")
            shutil.copytree(args.corpus, root, symlinks=True, ignore=shutil.ignore_patterns(*SKIP_DIRS))
        # The packages outside the copy: a scratch copy of an analyze
        # corpus resolves them (an in-place one is left as it is).
        self.external = not args.in_place and args.face == "analyze"
        if self.external:
            add_external(root, args.target)
        self.tree = Tree(root)
        self.faces = Faces(args, self.state, self.tree)
        if not args.in_place:
            rc, tail = self.faces.pub_get()
            if rc != 0:
                self.close()
                raise SystemExit("fuzz-parity: pub get failed in the scratch copy:\n" + tail)
            self.tree = Tree(root)
            self.faces.tree = self.tree
        self.verdicts = {}
        self.event_offsets = {}
        self.checked = False

    def check(self, step, index, evidence, notes):
        target = step.get("target") or self.args.target
        dq_cmd, oracle_cmd = self.faces.commands(target)
        rc, out, err, dq_secs = run(dq_cmd, self.tree.root, self.faces.env, self.args.timeout)
        try:
            dq_rows = self.faces.rows(out) if rc is not None else ["<timeout>"]
        except ValueError:
            dq_rows = ["<unreadable output: %s>" % out[:200].replace("\n", " ")]
        for verdict in VERDICT.findall(err):
            self.verdicts[verdict] = self.verdicts.get(verdict, 0) + 1
        events = self.library_events()
        # A miss writes its entries after the reply: let the daemon finish
        # before the next step edits the tree under it or stops it.
        deadline = time.monotonic() + 120
        while events and events[-1].startswith("library miss") and time.monotonic() < deadline:
            time.sleep(0.2)
            events += self.library_events()
        for event in events:
            self.verdicts[event] = self.verdicts.get(event, 0) + 1
        key = self.tree.key(self.args.face, target, self.args.sdk_version, self.faces.flutter)
        entry = self.cache.get(key)
        oracle_secs = 0.0
        if entry is None:
            orc, oout, oerr, oracle_secs = run(oracle_cmd, self.tree.root, self.faces.env, self.args.timeout)
            if orc is None:
                raise SystemExit("fuzz-parity: the oracle timed out at step %d: %s" % (index, " ".join(oracle_cmd)))
            try:
                entry = {"rc": orc, "rows": self.faces.rows(oout)}
            except ValueError:
                raise SystemExit("fuzz-parity: unreadable oracle output at step %d (rc %s):\n%s" % (index, orc, (oout + oerr)[-2000:]))
            self.cache.put(key, entry)
        if self.args.face == "test" and not self.checked and not entry["rows"]:
            # An empty first answer means the toolchain did not run (no
            # flutter, no pub get): parity over nothing proves nothing.
            raise SystemExit("fuzz-parity: the oracle reported no rows on the first check (rc %s): %s" % (entry["rc"], " ".join(oracle_cmd)))
        self.checked = True
        ok = entry["rows"] == dq_rows and entry["rc"] == rc
        result = {"ok": ok, "dartq_rc": rc, "oracle_rc": entry["rc"], "dartq_secs": round(dq_secs, 2), "oracle_secs": round(oracle_secs, 2), "rows": len(entry["rows"]), "target": target}
        if notes:
            result["notes"] = notes
        stats = [l for l in err.splitlines() if l.startswith("dartq ")]
        if stats:
            result["stats"] = stats
        if not ok:
            oracle = set(entry["rows"])
            dartq = set(dq_rows)
            result["missing"] = sorted(oracle - dartq)
            result["extra"] = sorted(dartq - oracle)
            if evidence:
                os.makedirs(evidence, exist_ok=True)
                with open(os.path.join(evidence, "step%03d.dartq.out" % index), "w") as f:
                    f.write(out)
                with open(os.path.join(evidence, "step%03d.dartq.err" % index), "w") as f:
                    f.write(err)
        return result

    def library_events(self):
        """The library-cache events the daemons and daemon-less clients
        logged since the last call: `library hit`, `library miss`,
        `library saved`, `library off` ..., and how each cold probe got its
        tree: `tree replayed` or `tree walked (why)`."""
        out = []
        for path in glob.glob(os.path.join(self.state, "xdg", "dartq", "analyzer", "daemons", "*", "events.log")):
            try:
                with open(path) as f:
                    text = f.read()
            except OSError:
                continue
            seen = self.event_offsets.get(path, 0)
            if len(text) < seen:
                seen = 0
            self.event_offsets[path] = len(text)
            for line in text[seen:].splitlines():
                tree = TREE_EVENT.search(line)
                if tree:
                    out.append("tree replayed" if tree.group(2) is None else "tree walked (" + tree.group(2) + ")")
                    continue
                found = LIBRARY_EVENT.search(line)
                if found:
                    why = found.group(2)
                    # The reason's shape, without the paths it names.
                    why = re.sub(r"[\w./-]*/[\w./-]*|\{[^}]*\}|[0-9a-f]{16,}", "*", why).strip() if why else ""
                    out.append("library " + found.group(1) + (" (" + why + ")" if why else ""))
        return out

    def play(self, steps, evidence=None):
        """Replays `steps` up to the first divergence: the per-step results."""
        results = []
        for index, step in enumerate(steps):
            notes = []
            apply_ops(self.tree, self.faces, step["ops"], notes)
            results.append(self.check(step, index, evidence, notes))
            if not results[-1]["ok"]:
                break
        return results

    def close(self):
        stop_processes(self.state)
        if self.args.plugin_hosts:
            # A host spawned through the link may name the shared path.
            stop_processes(self.args.plugin_hosts)
        if self.args.in_place:
            self.tree.restore()
        if not self.args.keep:
            shutil.rmtree(self.state, ignore_errors=True)


def signature(result):
    """What a divergence is about: the codes each side lacks, or the exit
    code alone when the rows agree."""
    sig = {("-", row.split("\t")[1]) for row in result["missing"]} | {("+", row.split("\t")[1]) for row in result["extra"]}
    return sig or {("rc", result["oracle_rc"], result["dartq_rc"])}


def first_divergence(args, cache, steps, label):
    session = Session(args, cache, label)
    try:
        results = session.play(steps)
    finally:
        session.close()
    for index, result in enumerate(results):
        if not result["ok"]:
            return index, signature(result)
    return None, None


def collapse(delta):
    ops = []
    for rel, text in sorted(delta.items()):
        ops.append({"op": "delete", "path": rel} if text is None else {"op": "write", "path": rel, "text": text})
    return {"kind": "collapsed", "ops": ops}


def ddmin(items, fails, budget):
    n = 2
    while len(items) >= 2 and budget[0] > 0:
        chunk = -(-len(items) // n)
        reduced = False
        for start in range(0, len(items), chunk):
            cand = items[:start] + items[start + chunk :]
            if cand and fails(cand):
                items, n, reduced = cand, max(n - 1, 2), True
                break
        if not reduced:
            if n >= len(items):
                break
            n = min(len(items), n * 2)
    return items


def shrink(args, cache, steps, deltas, index, wanted):
    """The shortest reproduction found within the trial budget: the cold
    final state, then [collapsed prefix, failing step], then ddmin over
    steps and over each step's operations. A trial counts only when it
    diverges the same way (`wanted`: a shared signature item), so the
    shrinker never drifts onto an unrelated divergence."""
    budget = [args.shrink_budget]

    def fails(cand):
        if budget[0] <= 0:
            return False
        budget[0] -= 1
        at, sig = first_divergence(args, cache, cand, "shrink")
        same = at is not None and bool(sig & wanted)
        verdict = "diverges" if same else ("diverges otherwise %s" % sorted(sig) if at is not None else "agrees")
        log("  shrink trial: %d step(s), %d op(s) -> %s" % (len(cand), sum(len(s["ops"]) for s in cand), verdict))
        if same:
            del cand[at + 1 :]
        return same

    best = steps[: index + 1]
    cold = [dict(collapse(deltas[index]), target=steps[index].get("target"))]
    two = [collapse(deltas[index - 1]), steps[index]] if index > 0 else None
    if fails(cold):
        best = cold
    elif two and fails(two):
        best = two
    best = ddmin(list(best), fails, budget)
    for i in range(len(best)):
        if len(best[i]["ops"]) > 1:
            ops = ddmin(list(best[i]["ops"]), lambda o, i=i: fails(best[:i] + [dict(best[i], ops=o)] + best[i + 1 :]), budget)
            best = best[:i] + [dict(best[i], ops=ops)] + best[i + 1 :]
    return best


# -- driver ------------------------------------------------------------------


def sdk_version(sdk):
    with open(os.path.join(sdk, "version")) as f:
        return f.read().strip()


def scenario_doc(args, steps, seed):
    corpus = os.path.relpath(args.corpus, REPO) if args.corpus.startswith(REPO + os.sep) else "<external>"
    return {"face": args.face, "corpus": corpus, "target": args.target, "seed": seed, "sdk": args.sdk_version, "steps": steps}


def fuzz_seed(args, cache, label, seed, scenario=None):
    evidence = os.path.join(args.out, label)
    os.makedirs(evidence, exist_ok=True)
    session = Session(args, cache, label)
    steps, results, deltas = [], [], []
    started = time.monotonic()
    failure = None
    try:
        gen = Generator(random.Random(seed), session.tree, args, session.external)
        total = len(scenario) if scenario is not None else args.steps
        for index in range(total):
            notes = []
            if scenario is not None:
                step = scenario[index]
                apply_ops(session.tree, session.faces, step["ops"], notes)
            else:
                step = gen.step(lambda ops: apply_ops(session.tree, session.faces, ops, notes))
            steps.append(step)
            result = session.check(step, index, evidence, notes)
            results.append(result)
            deltas.append(session.tree.delta())
            mark = "ok" if result["ok"] else "DIVERGED"
            log("[%s] step %d/%d %-28s %s  rows=%d rc=%s/%s dartq=%.1fs oracle=%s%s" % (
                label, index + 1, total, step["kind"][:28], mark, result["rows"], result["dartq_rc"], result["oracle_rc"],
                result["dartq_secs"], ("%.1fs" % result["oracle_secs"]) if result["oracle_secs"] else "cached",
                ("  " + "; ".join(result["notes"])) if result.get("notes") else ""))
            if not result["ok"]:
                for row in result["missing"]:
                    log("    - " + row)
                for row in result["extra"]:
                    log("    + " + row)
                failure = index
                break
        verdicts = dict(session.verdicts)
    finally:
        session.close()
    summary = {"seed": seed, "steps": len(results), "ok": failure is None, "seconds": round(time.monotonic() - started, 1), "verdicts": verdicts}
    with open(os.path.join(evidence, "scenario.json"), "w") as f:
        json.dump(scenario_doc(args, steps, seed), f, indent=1)
    with open(os.path.join(evidence, "results.json"), "w") as f:
        json.dump(results, f, indent=1)
    if failure is not None:
        summary["failed_step"] = failure + 1
        summary["kind"] = steps[failure]["kind"]
        summary["missing"] = results[failure]["missing"]
        summary["extra"] = results[failure]["extra"]
        minimal = steps[: failure + 1] if args.no_shrink else shrink(args, cache, steps, deltas, failure, signature(results[failure]))
        repro = os.path.join(evidence, "repro.json")
        with open(repro, "w") as f:
            json.dump(scenario_doc(args, minimal, seed), f, indent=1)
        summary["repro"] = repro
        summary["repro_steps"] = len(minimal)
        summary["repro_command"] = "scripts/fuzz-parity.sh --face %s --corpus %s --target %s%s --scenario %s" % (
            args.face, args.corpus, args.target, " --library-cache" if args.library_cache else "", repro)
        log("[%s] DIVERGED at step %d (%s); reproduction: %d step(s)\n  %s" % (label, failure + 1, steps[failure]["kind"], len(minimal), summary["repro_command"]))
    return summary


def warm_plugin_hosts(args, cache):
    """Builds the corpus's plugin host before any run. A run's end stops its
    resident daemon, and with it a host build still going in the background,
    so a cold build longer than one run would start over in the next; this
    session stays, asking again while the host builds, until the sidecar
    serves. A stamp in the shared directory
    (SDK, dartq binary, corpus) keeps a repeat invocation from warming again."""
    digest = hashlib.sha256()
    with open(args.dartq, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            digest.update(chunk)
    ident = "%s %s %s" % (args.sdk_version, digest.hexdigest(), args.corpus)
    stamp = os.path.join(args.plugin_hosts, ".warm")
    if os.path.isfile(stamp) and open(stamp).read() == ident:
        log("fuzz-parity: plugin hosts already warm")
        return
    session = Session(args, cache, "warm")
    started = time.monotonic()
    try:
        command = session.faces.commands(args.target)[0]
        while True:
            rc, _, err, secs = run(command, session.tree.root, session.faces.env, args.timeout)
            note = next((line for line in err.splitlines() if "plugin sidecar" in line), "")
            log("fuzz-parity: warm-up analyze rc=%s %.1fs %s" % (rc, secs, note.strip() or "(no sidecar note)"))
            if "plugin sidecar on" in note:
                break
            # A host not built yet: "is still building" while a start
            # waits on it, "is building" while the main server runs the
            # plugins beside the build (a small context's first ask).
            if "still building" not in note and "is building" not in note:
                raise SystemExit("fuzz-parity: the plugin sidecar does not serve this corpus: %s" % (note.strip() or err[-400:]))
            if time.monotonic() - started > args.warm_timeout:
                raise SystemExit("fuzz-parity: the plugin host was not ready after %ds" % args.warm_timeout)
            time.sleep(5)
    finally:
        session.close()
    with open(stamp, "w") as f:
        f.write(ident)
    log("fuzz-parity: plugin hosts warm in %.0fs" % (time.monotonic() - started))


def main():
    parser = argparse.ArgumentParser(prog="scripts/fuzz-parity.sh")
    parser.add_argument("--face", choices=["analyze", "test"], help="default analyze (or the scenario's)")
    parser.add_argument("--corpus", help="workspace root to play on (default: tests/fuzz/workspace, or tests/testface/dart_pkg for --face test)")
    parser.add_argument("--target", help="analyze target relative to the corpus root: a module path or . (the workspace; the default, or the scenario's)")
    parser.add_argument("--in-place", action="store_true", help="edit the corpus itself (restored at exit) instead of a scratch copy")
    parser.add_argument("--steps", type=int, default=20)
    parser.add_argument("--seed", type=int, action="append", help="repeatable; each seed is one independent run (default 1)")
    parser.add_argument("--scenario", action="append", help="replay a saved scenario file instead of generating steps (repeatable; each one an independent run)")
    parser.add_argument("--ops", help="comma-separated operation kinds to draw from (default: all of the face's)")
    parser.add_argument("--cold", type=float, default=0.0, help="analyze: the probability a step's ask finds no resident (its residents are stopped after the edit); implies --library-cache (default 0)")
    parser.add_argument("--library-cache", action="store_true", help="analyze: run dartq with the library cache on and answer records off")
    parser.add_argument("--sdk", help="Dart SDK root (default: $DART_SDK, else the fvm default's)")
    parser.add_argument("--flutter", help="flutter executable for a Flutter corpus (default: the one beside the SDK)")
    parser.add_argument("--dartq", default=os.path.join(REPO, "target", "release", "dartq"))
    parser.add_argument("--out", help="evidence directory (default target/evidence/fuzz-parity/<face>)")
    parser.add_argument("--oracle-cache", default=os.path.join(REPO, "target", "fuzz-parity", "oracle-cache"))
    # Short by default: the resident daemon's unix socket lives under the
    # state root, and a socket path past SUN_LEN (104 bytes on macOS) has
    # no daemon — every check would cold-start a one-shot server instead.
    parser.add_argument("--scratch", default="/tmp" if os.path.isdir("/tmp") else None, help="parent of the scratch state directories (default /tmp)")
    parser.add_argument("--timeout", type=int, default=900, help="seconds per command")
    parser.add_argument("--no-shrink", action="store_true")
    parser.add_argument("--shrink-budget", type=int, default=24, help="replay trials the shrinker may spend")
    parser.add_argument("--keep", action="store_true", help="keep the scratch state directories")
    parser.add_argument("--plugin-hosts", help="a directory every run links its plugin-host cache to, so the sidecar host builds once (default: private per run)")
    parser.add_argument("--warm-plugin-hosts", action="store_true", help="only build the corpus's plugin host into --plugin-hosts (waiting for a slow build), then exit; a run with --plugin-hosts does this first when needed")
    parser.add_argument("--warm-timeout", type=int, default=1500, help="seconds the warm-up waits for a host build")
    args = parser.parse_args()
    args.library_cache = args.library_cache or args.cold > 0

    docs = []
    for path in args.scenario or []:
        with open(path) as f:
            docs.append((path, json.load(f)))
    for path, doc in docs:
        # A saved scenario names its face, target and (in-repo) corpus;
        # one invocation replays scenarios of one shape.
        corpus = os.path.join(REPO, doc["corpus"]) if doc.get("corpus", "<external>") != "<external>" else None
        args.face = args.face or doc.get("face")
        args.target = args.target or doc.get("target")
        args.corpus = args.corpus or corpus
        if (doc.get("face"), doc.get("target")) != (args.face, args.target) or (corpus and os.path.realpath(corpus) != os.path.realpath(args.corpus)):
            raise SystemExit("fuzz-parity: %s is a %s scenario over %s (target %s); this run is %s over %s (target %s)" % (
                path, doc.get("face"), doc.get("corpus"), doc.get("target"), args.face, args.corpus, args.target))
    args.face = args.face or "analyze"
    args.target = args.target or "."
    if args.corpus is None:
        args.corpus = os.path.join(REPO, "tests", "fuzz", "workspace") if args.face == "analyze" else os.path.join(REPO, "tests", "testface", "dart_pkg")
    args.corpus = os.path.realpath(args.corpus)
    if not os.path.isfile(os.path.join(args.corpus, "pubspec.yaml")):
        raise SystemExit("fuzz-parity: no pubspec.yaml at the corpus root %s" % args.corpus)
    if args.sdk is None:
        args.sdk = os.environ.get("DART_SDK") or os.path.expanduser("~/fvm/default/bin/cache/dart-sdk")
    args.sdk = os.path.realpath(args.sdk)
    if not os.path.isfile(os.path.join(args.sdk, "version")):
        raise SystemExit("fuzz-parity: not a Dart SDK root: %s (set --sdk or DART_SDK)" % args.sdk)
    if args.flutter is None:
        beside = os.path.realpath(os.path.join(args.sdk, "..", "..", "flutter"))
        args.flutter = beside if os.path.isfile(beside) else shutil.which("flutter")
    args.sdk_version = sdk_version(args.sdk)
    if not os.access(args.dartq, os.X_OK):
        raise SystemExit("fuzz-parity: dartq binary missing at %s (cargo build --release -p dartq-cli)" % args.dartq)
    args.out = args.out or os.path.join(REPO, "target", "evidence", "fuzz-parity", args.face)
    os.makedirs(args.out, exist_ok=True)
    cache = OracleCache(args.oracle_cache)

    if args.warm_plugin_hosts and not args.plugin_hosts:
        raise SystemExit("fuzz-parity: --warm-plugin-hosts needs --plugin-hosts")
    if args.plugin_hosts:
        args.plugin_hosts = os.path.realpath(args.plugin_hosts)
        os.makedirs(args.plugin_hosts, exist_ok=True)
        if args.face == "analyze" and not args.in_place:
            warm_plugin_hosts(args, cache)
        if args.warm_plugin_hosts:
            return 0
    if docs:
        runs = [(os.path.splitext(os.path.basename(path))[0], doc.get("seed", 0), doc["steps"]) for path, doc in docs]
    else:
        runs = [("seed%s" % seed, seed, None) for seed in args.seed or [1]]

    signal.signal(signal.SIGTERM, lambda *_: sys.exit(130))
    summaries = []
    started = time.monotonic()
    for label, seed, scenario in runs:
        summaries.append(fuzz_seed(args, cache, label, seed, scenario))
    report = {
        "face": args.face, "corpus": args.corpus, "target": args.target, "sdk": args.sdk_version,
        "runs": summaries, "oracle_cache": {"hits": cache.hits, "misses": cache.misses},
        "seconds": round(time.monotonic() - started, 1),
    }
    with open(os.path.join(args.out, "summary.json"), "w") as f:
        json.dump(report, f, indent=1)
    steps = sum(s["steps"] for s in summaries)
    failed = [s for s in summaries if not s["ok"]]
    log("fuzz-parity: %s over %s (target %s): %d run(s), %d step(s), %d diverged; oracle cache %d hit(s) / %d run(s); %.0fs" % (
        args.face, os.path.relpath(args.corpus, REPO) if args.corpus.startswith(REPO + os.sep) else args.corpus, args.target,
        len(summaries), steps, len(failed), cache.hits, cache.misses, report["seconds"]))
    for s in summaries:
        if s.get("verdicts"):
            log("  seed %s verdicts: %s" % (s["seed"], ", ".join("%s %d" % kv for kv in sorted(s["verdicts"].items()))))
    for s in failed:
        log("  seed %s diverged at step %d (%s): %s" % (s["seed"], s["failed_step"], s["kind"], s["repro_command"]))
    log("  summary: %s" % os.path.join(args.out, "summary.json"))
    return 1 if failed else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except SystemExit as stop:
        if isinstance(stop.code, str):
            print(stop.code, file=sys.stderr)
            sys.exit(2)
        raise
