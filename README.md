# dartq

dartq is a semantic analysis engine for Dart and Flutter, written in Rust.
It targets CLI and CI usage as a replacement for `dart analyze`, with AI
coding agents as its first-class users: machine-readable output, incremental
re-analysis, a bounded memory footprint (the daemon arms a 2048 MiB budget
ladder by default; the CLI arms it with `--memory-limit`), and multi-SDK
support. The official Dart analyzer is the semantic oracle — dartq
replicates the diagnostic faces covered by its differential gates (results
in [Differential Testing](#differential-testing)) and exceeds the oracle's
measured performance envelope, and every semantic claim is validated by
differential testing against `dart analyze`. The governing charter fixes
the priority order once: correctness against the oracle is the
non-negotiable floor, and above that floor extreme performance and a
bounded memory footprint outrank every other consideration.

## Quickstart

Prebuilt binaries ship on the releases page as
`dartq-<version>-<os>-<arch>.tar.gz` (`os` is `macos` or `linux`, `arch`
is `arm64` or `x86_64`), each with a `.sha256` sidecar. On macOS, the
Homebrew tap installs the same binaries:

```bash
brew tap fluttercandies/dartq
brew install dartq
```

Building from source:

```bash
cargo build --release -p dartq-cli   # the binary lands at target/release/dartq

# Delegate to the official analyzer (the default backend): full semantic
# analysis over a package directory with plugin support — syntax
# diagnostics in the oracle's machine format by default.
target/release/dartq analyze .
target/release/dartq check lib/ test/

# The in-process dartq engine (experimental — diagnostic parity is still
# converging; `--engine` opts in). Same faces, same exit tiers.
target/release/dartq analyze --engine . --sdk <dart-sdk-root>
target/release/dartq check --engine lib/ test/
```

For differential confidence, the same faces are compared against
`dart analyze` on real-world projects taken straight from the local pub
cache — see [Differential Testing](#differential-testing).

## Design Pillars

1. **Performance** — end-to-end budgets: cold/warm start, incremental
   latency, cache hit rate, parallelism; controlled memory is the premise,
   not the goal.
2. **Design** — one-way layering, a strict identity model, a single source
   of truth per fact, data-driven evolution.
3. **AI-first** — every API treats AI agents as first-class users:
   structured output, impact prediction, cancellation, concurrency.
4. **Token economy** — output is a cost: tiered verbosity, stable
   references, deltas, batch queries; fewest tokens for equal information.
5. **Extensibility** — new Dart versions, experiments, platforms, and
   plugins are "add data / add rules", never "change the architecture".
6. **Analyzer replacement** — `dartq analyze` / `dartq check` take the
   place of `dart analyze` (machine-readable superset): they delegate to
   the official analyzer by default, with the in-process engine one
   `--engine` flag away, measured against the official analyzer as the
   oracle.

## Build

```bash
cargo build -p dartq-cli          # the binary lands at target/debug/dartq
cargo build --release -p dartq-cli
cargo test --workspace
```

The toolchain is pinned by `rust-toolchain.toml` (Rust 1.96.0, edition
2024, resolver "3"). `Cargo.lock` is committed: the workspace ships
binary (`dartq-cli`). Concurrent cargo invocations share
`target/` under a workspace-pinned job cap (`.cargo/config.toml`,
`jobs = 2`).

## Command Surface

`dartq` has twelve commands. Every flag below is parsed by the CLI — run
`dartq <command> --help` for the full grammar.

| Command | Purpose |
| --- | --- |
| `analyze` | Package-directory analysis: delegates to the official analyzer by default, `--engine` the in-process engine |
| `check` | Scan + parse only — the differential face against `dart analyze` (same `--engine` opt-in) |
| `compatibility` | One file under several SDK roots: a per-axis compatibility matrix (`compat` remains as an alias) |
| `daemon` | JSON-RPC daemon over stdin/stdout (`dartq/*` methods) |
| `explain` | One-stop AI report for one symbol over the analyzed workspace |
| `fix` | Emit or apply anchored fix patches (`--dry-run` only prints them) |
| `assists` | Query plugin hosts' assists for one file location (report-only) |
| `index` | Build the symbol index over the analyzed workspace and report what it built |
| `impact` | Assess what a change to one file would affect |
| `query` | Query the symbol index — faces: `symbol`, `references`, `callers`, `implementations`, `dependencies`, `batch` |
| `rename` | Rename one symbol across the analyzed workspace (dry run prints the machine-readable edit set; `--write` applies it in place) |
| `version` | Print the version |

```bash
# Delegate to the official analyzer (the default backend): syntax and
# semantic diagnostics in the oracle's machine format by default — one
# SEVERITY|TYPE|CODE|FILE|LINE|COL|LENGTH|MESSAGE row per diagnostic.
dartq check lib/ test/
# ERROR|SYNTACTIC_ERROR|EXPECTED_TOKEN|lib/broken.dart|2|11|1|Expected to find ';'.
dartq check lib/ --format=json

# The in-process engine (`--engine`, experimental): the same faces over
# dartq's own scan/parse/resolve pipeline — over a package directory (needs
# pubspec.yaml and .dart_tool/package_config.json): pub faces, discovery,
# scan, parse, resolution. Formats: machine rows (default), human groups,
# or one single-line JSON envelope — at the daemon's default verbosity,
# the same bytes the daemon's dartq/analyze answers with (its verbosity
# tiers add or reduce row fields).
dartq analyze --engine ~/src/my_app
dartq analyze --engine ~/src/my_app --format=human
dartq analyze --engine ~/src/my_app --format=json

# Symbol index: declarations of one name plus resolved references to them —
# machine rows (DECL/REF, stable field order) or one-line JSON.
dartq query symbol Foo
# DECL|lib/models/user.dart|-|class|Foo|3|7|24
dartq query symbol Foo --format=json
dartq query callers Foo
dartq query implementations Foo
dartq query dependencies Foo

# Batch query: every --symbol x --kind answered in one workspace assembly.
dartq query batch --symbol Foo --symbol Bar --kinds callers

# Explain: the one-stop JSON report for one symbol.
dartq explain Foo

# Index: build the symbol index over the analyzed workspace and report
# what it built (one single-line JSON object).
dartq index ~/src/my_app

# Impact: what depends on one file's API surface (a hypothetical change —
# a CLI run holds no edit baseline; the daemon passes real diffs).
dartq impact lib/models/user.dart

# Rename: rename one symbol across the analyzed workspace — the anchor is
# PATH:LINE:COL (or PATH:OFFSET); the dry run prints the machine-readable
# edit set, --write applies it in place.
dartq rename lib/models/user.dart:3:7 --new-name Bar --write

# Compatibility matrix: one file analyzed under several SDK roots.
dartq compatibility lib/api.dart --sdk-root ~/fvm/versions/3.5.0 \
                                 --sdk-root ~/fvm/versions/3.13.0
# Or through dartq.yaml contexts (see below); both flags are repeatable.
dartq compatibility lib/api.dart --context beta

# Fixes: --dry-run only prints the patch document; without it, edits
# apply in place — a file changed since its analysis is refused as stale.
dartq fix lib/ --dry-run
dartq fix lib/

# Assists: plugin hosts' proposals for one file location (report-only;
# --offset/--length are UTF-16, defaulting to the file start).
dartq assists lib/ui/form.dart --offset 512 --length 16

# The daemon: the JSON-RPC daemon over stdin/stdout (see "Daemon" below); add
# --watch to re-analyze after on-disk changes settle.
dartq daemon ~/src/my_app

# Version.
dartq version
dartq --version
```

Severity-sensitive flags mirror the oracle on `check`/`analyze`:
warnings are fatal by default (`--no-fatal-warnings` clears that), infos
are not (`--fatal-infos` opts in). Both faces take `-v`/`--verbosity
concise|default|verbose` — the machine-row volume tier: `concise` drops
the message field, `default` is the oracle machine row, `verbose` appends
the correctionMessage — and `--metrics-json PATH`: one JSON object at exit
with file/LOC/diagnostic counts, phase timings, library cache counters,
and peak RSS. On `analyze --engine` the engine-only flags come into play:
`--overlay PATH=FILE` (repeatable: analyze PATH with FILE's content
instead of the on-disk bytes, `-` reads stdin — the AI-agent edit case),
`--memory-limit MiB` (off by default on the CLI — unlimited; the tiered
degradation ladder fires an INFO `dartq/memory_degraded` row on breach),
`--trace-events PATH` (one JSONL engine event per line), and
`--cache-size-limit SIZE` (the persistent content store cap).

## Verbosity Tiers

`-v`/`--verbosity` carries two vocabularies — one per face family. Neither
changes the result set: the tiers move output volume only.

Machine-row volume on `check`/`analyze` (the machine format only — the JSON
and human faces ignore it):

| Tier | What prints |
| --- | --- |
| `concise` | the identifying `SEVERITY\|TYPE\|CODE\|FILE\|LINE\|COL\|LENGTH` prefix — the message field drops |
| `default` | the oracle machine row verbatim |
| `verbose` | the default row plus a ninth field: the correctionMessage (`-` when absent) |

Report detail on `explain` (the schema's verbosity table):

| Tier | What prints |
| --- | --- |
| `minimal` | the declaration locators only — the section arrays swap for `counts` |
| `compact` | every section as an array, empty sections included (the default) |
| `full` | compact — the canonical tables list no explain-only extras |

## Exit Codes

The diagnostics faces (`check`, `analyze`) use dartdev's analyze
semantics — the oracle-parity tiers:

| Code | Meaning |
| --- | --- |
| 0 | clean, or infos present without `--fatal-infos` |
| 1 | fatal infos (`--fatal-infos`) |
| 2 | fatal warnings (the default) |
| 3 | any error |
| 4 | internal failure (stdout stays empty — a partial set never poses as a result) |
| 64 | usage error (bad flags, missing paths/package config/SDK) |
| 75 | the job gate gave up on the host: critical memory pressure, or too little clean memory for a lone job, for 5 minutes (`DARTQ_HOST_WAIT_SECS`) |

The query-family faces (`query`, `impact`, `compatibility`, `fix`, `assists`,
`index`, `explain`) use the query tiers: 0 on a successful query — zero
results and incompatible compat axes are the answer's data, not failures;
stale fix anchors are safe no-ops — plus 64 usage and 4 internal.

Compatibility notes — declared divergences from the oracle's CLI surface:

- A file that exists but cannot be read aborts the run at the internal
  tier (rc 4); the oracle lands empty content and continues.
- `-v` is the verbosity-tier option; scripts carrying
  `dart analyze -v <dir>` must switch to `--verbosity <tier>` or drop it.
- Sources over the internal span-capacity bound are refused (`check`) or
  skipped with a `dartq/source_rejected` advisory row (`analyze`); the
  oracle has no equivalent bound.
- The default-format (human) layout is dartq's own and may change; pin
  `--format=machine` or `--format=json` for a stable contract.
- Plain `--help` lists every flag a face parses — including
  `--format`, `--packages` and `--sdk-path`, which the oracle shows only
  under verbose help; machine consumers discover capability through
  help, and parsing is unchanged either way.
- With `--sdk-path` absent, the SDK comes from `$DART_SDK` and nothing
  else is probed — the oracle instead defaults to the SDK running
  dartdev; a missing SDK is an explicit usage error (rc 64), not a
  guessed default.
- On the internal tier (rc 4) stdout stays empty and the hint line goes
  to stderr (`dartq: internal error: ...`); the oracle prints
  `Please report this at dartbug.com.` on stdout — a stream dartq keeps
  data-only for machine consumers.

## Daemon

`dartq daemon <dir>` serves dartq's JSON-RPC face over stdin/stdout:
hand-written `Content-Length` framing, JSON-RPC 2.0, one client. The server
is ready at startup — no handshake — and a client close (EOF) is the
session's only end signal. Edits report through the `dartq/sync`
notification (`{paths: [...]}`; the daemon re-reads disk truth), merged
diagnostic sets push as `dartq/diagnostics` notifications (a pure diff
against the baseline), and `dartq/cancel` (`{id}`) cancels a queued
request. Each turn batches all queued work — N edits collapse into one
apply plus one analysis.

The `daemon` subcommand takes the session shape up front: `--context`
(repeatable — a `dartq.yaml` context label to serve alongside the default
context; with no `--context`, every declared context is served),
`--memory-limit MiB` (the tiered degradation ladder the analyze face arms,
default 2048 MiB armed), `--cache-size-limit SIZE`
(`NUMBER [KiB|MiB|GiB]`, a bare number is bytes; unset keeps the content
store unarmed), `--trace-events PATH` (a JSONL engine-event sink for the
default context), and `--watch` (re-analyze after on-disk changes settle).

Fifteen `dartq/*` methods mirror the CLI commands and session management:
`dartq/analyze` (merged diagnostics, document URIs), `dartq/check`,
`dartq/query`,
`dartq/queryBatch` (many symbols x kinds in one round trip),
`dartq/resolveAt`, `dartq/completion`, `dartq/index`,
`dartq/impact`, `dartq/explain`, `dartq/fix`, `dartq/assists`, and
`dartq/compat` (canonical path labels; `dartq/compat` requires explicit
`sdk_roots` — the CLI's `$DART_SDK` fallback has no daemon equivalent) —
plus the `dartq/overlay.set` / `dartq/overlay.commit` / `dartq/overlay.clear`
staging faces for multi-agent overlay views. Staged `dartq/fix` /
`dartq/assists` jobs push one `dartq/fixProgress` notification (the job's
id and method) when they dispatch, ahead of the completion answer. Engine-view requests accept an
optional `agentId` (analyze the agent's overlay view) and `context` (a
`dartq.yaml` context); row-bearing answers honor a `since` cursor for delta
economics. Every answer carries `schema_version` and an optional
`verbosity` tier. Example frame:

```text
Content-Length: 71

{"jsonrpc":"2.0","id":1,"method":"dartq/query","params":{"name":"Foo"}}
```

Every session runs inside fixed budgets: a message body past 16 MiB is
rejected at the frame reader, and the multi-agent overlay store is capped
per agent — at most 256 live agents, each staging at most 64 files and
64 MiB of content — and session-wide at 256 MiB across all agents; path
admission stops at a session-wide ceiling of 262,144 live paths. A
request past any overlay cap answers `INVALID_PARAMS` instead of growing
the session.

## IDE Integration

When VS Code or a JetBrains IDE already runs a Dart analysis server over the
workspace, `dartq analyze` can take its answer from that server instead of
starting one of its own — only when it can show the answer is the one
`dart analyze` would give; otherwise it falls back to its own path, and the
output is the same either way (`--stats` names the `ide` arm when it
answered).

```bash
dartq ide enable    # once; again after installing another IDE
dartq ide status    # JSON lines: the wiring, each IDE, each live IDE session
dartq ide disable   # undo every edit (--purge also deletes ~/.dartq/ide)
```

`enable` writes `~/.dartq/ide/trampoline.dart` (a Dart source file, so any
SDK runs it) and points the IDEs at it:

| IDE | Where | What |
| --- | --- | --- |
| VS Code, Insiders, Cursor, Windsurf, VSCodium, Kiro | user `settings.json` (macOS `~/Library/Application Support/<product>/User`, Linux `${XDG_CONFIG_HOME:-~/.config}/<product>/User`, or `$VSCODE_APPDATA/<product>/User`) | `"dart.analyzerPath"`, only where the Dart extension is installed; comments and every other byte of the file are kept |
| IntelliJ IDEA, Android Studio, WebStorm and the other JetBrains IDEs | the user vmoptions file the launcher reads: a `<install>.vmoptions` beside a Toolbox-style install, else `<config>/<product>.vmoptions` (`<product>64.vmoptions` on Linux) | one `-Ddart.server.vm.options=<trampoline>` line; only the Dart plugin reads it, so it is inert in an IDE without one |

VS Code restarts its analysis server by itself; a JetBrains IDE reads
vmoptions at startup, so `enable` names the IDEs to restart once. Every
edited file is backed up under `~/.dartq/ide/backup/` first; `disable`
restores it byte for byte, or removes just dartq's edit when the file
changed since. `enable` leaves a file alone and says why — and what to do —
when the user already set `dart.analyzerPath` (`--force` replaces it, and
`disable` puts it back), the JetBrains Registry sets the key itself, the
file is a symlink (`--force` edits through it), or a settings file cannot be
edited without guessing. `--dry-run` prints the plan and writes nothing.

`ide.enabled` in `~/.dartq/dartq.yaml` is the switch `enable` and `disable`
flip (a project `dartq.yaml` can override it); `DARTQ_IDE=0|1|shadow`
overrides both, and `shadow` keeps dartq's own answer while comparing the
IDE's on stderr. With the switch off, `dartq analyze` never contacts an IDE.

A repository whose committed `.vscode/settings.json` sets
`dart.analyzerPath` wins over the user setting (`dartq ide status` run inside
it says so). `dartq ide enable --project [DIR]` wires such a repository for
everyone who clones it: it writes the trampoline to
`.dartq/ide/trampoline.dart` in the repository (`--path` picks another
place) and points the workspace setting at it by a relative path; commit
both files. `dartq ide disable --project` restores the setting (`--purge`
also deletes the trampoline). JetBrains IDEs have no project-level
equivalent and stay per user. The committed trampoline is code every
collaborator's IDE runs: review a change to it like any other source.

The IDE always gets a working server. The trampoline holds no path of its
own; it runs the dartq that `~/.dartq/ide/dartq` records, else the first
`dartq` on `PATH`, else one in `/opt/homebrew/bin`, `/usr/local/bin` or
`~/.cargo/bin`, after a probe (`dartq ide proxy --check --contract 1`) that a
dartq without the proxy, or with another trampoline contract, fails. It then
replaces itself (`execv`) with `dartq ide proxy`, which runs the SDK's stock
`dart language-server` and forwards every message unchanged — or, with no
dartq that passes the probe, with the stock server directly. Measured on an Apple Silicon Mac with Dart 3.12.2, from process
start to the `initialize` response of an empty LSP workspace (median of 11
warm runs; the IDE pays it once per server start):

| | Startup | Resident memory added |
| --- | --- | --- |
| `dart language-server` (stock) | 39 ms | — |
| `dartq ide proxy` started directly | 49 ms | 15 MB (the proxy and its guard) |
| via the trampoline | 204 ms | 15 MB — no Dart VM stays behind after `execv` |

The trampoline's own cost is the VM compiling it from source (about 120 ms
of the 165); its first start after `enable` wrote it took 0.55–0.83 s.

Not detected: Windows, remote IDEs (SSH, WSL, Dev Containers), VS Code
portable mode and `--user-data-dir`, and a `<PRODUCT>_VM_OPTIONS` file set
only in the IDE's own environment.

## Workspace Config: dartq.yaml

An optional `dartq.yaml` at the workspace root configures the faces. It is
all-optional — an absent file is the zero-config default — unknown keys are
ignored, and an optional `version` key (currently `1`) guards the shape.
Today `contexts` feeds `dartq compatibility`, and `cache` / `build_cache`
feed the cache faces (see [Caches](#caches)); the other sections are parsed
and validated ahead of their consumers.

```yaml
version: 1

# The workspace's SDK — the engine faces' third resolution step, after the
# `--sdk` flag and `$DART_SDK` (then `.fvmrc`, PATH `dart`, fvm default).
sdk: fvm:3.29.3

# Named SDK contexts — `dartq compatibility --context <label>` axes, in file order.
contexts:
  stable:
    sdk: system            # $DART_SDK
  beta:
    sdk: fvm:3.13.0        # an FVM-installed version
  pinned:
    sdk: path:sdks/dart-3.5  # relative to the workspace root
    target: io             # io | web | wasm
    define:                # -D variables for the context's conditional env
      MY_FLAG: "1"

# Generated-file policy.
generated:
  include: false
  editable: false
  patterns: ["*.g.dart", "*.freezed.dart"]

memory:
  limit_mib: 2048
  max_concurrent: 1        # heavy jobs running at once across the machine
cache:
  size_limit_gib: 8
```

`memory.max_concurrent` (or `DARTQ_MAX_CONCURRENT`; unset is unlimited)
caps the heavy jobs *running* at once across every dartq process of the
user: per-run analyses, engine runs, test runs, Flutter builds, and a
resident analyzer or session daemon while it computes (a cold analysis,
an incremental settle, a plugin host rebuild, a standby adoption). An
idle resident holds only its memory lease, so idle residents of several
worktrees live side by side under `max_concurrent: 1`; one that turns
busy takes a slot first, waiting in line behind the jobs running. An
answer that computes nothing (an unchanged tree, an answered-turn
record) takes no slot. Memory alone releases idle residents: an
admission short of memory releases them least recently used first, and
sustained shortfall or critical pressure releases them all.

## Caches

dartq keeps its on-disk state under `~/.cache/dartq/` (XDG-respecting), one
directory per face:

| Directory | Face |
| --- | --- |
| `snapshots/` | L2 facts snapshots — one generation directory per save, evicted whole |
| `store/` | L3 content store — source blobs sharded by content digest, LRU under a byte cap |
| `cas/` | the `flutter` shim's build cache — flutter tool outputs, content-addressed |
| `shims/` | which `dart` a version manager's shim runs in a folder, kept until what the manager reads changes |
| `sessions/` | resident-session registry — runtime state, reported but never collected |

`dartq cache stats` prints one JSON line per face plus a total (read-only).
`dartq cache gc` runs each store's own eviction pass at its resolved cap and,
on the content face, additionally sweeps debris eviction cannot see back —
blobs no manifest row references and torn `.tmp` writes, both only past an
age guard that spares any in-flight write. `dartq bcache stats|gc` manage
the build cache alone; a face that fails prints its own `error` line and
the others still report.

The Flutter build cache runs through two explicit doors: `dartq flutter
<args…>` (forward flutter's arguments verbatim — modeled invocations
(`build`, `run`, `test`) cache their tool outputs in the CAS store, the
rest pass through) and, as an opt-in, the `~/.dartq/bin/flutter` PATH
shim that `dartq shim install` links (plain `flutter` calls get
intercepted when that directory sits ahead of the real flutter on
`PATH`; `dartq shim remove` unlinks it). `dartq init` scaffolds a
`dartq.yaml` (only when none exists) — the cache is on with its
defaults from the first run; `build_cache.enabled: false` in
`dartq.yaml` is the one spelling that turns it off.

fvm is a first-class input to the same chain: the first `.fvmrc` walking
upward from the project directory pins a Flutter version
(`~/.fvm/versions/<v>`, or the pre-3.0 `~/fvm/versions/<v>`) for every
face — the `flutter`/`dart` binary lookups and the SDK root alike —
ahead of `PATH` and the fvm default. An uninstalled pin notes itself on
stderr and falls through, never a refusal. `dartq fvm flutter <args…>`
and `dartq fvm dart <args…>` are the explicit spellings: the same faces
restricted to the fvm chain (`.fvmrc` → the fvm default → `PATH` as the
last resort), with `dartq fvm dart analyze` routing into dartq's analyze
face like the `dart` shim does.

Every face's `test` line is `dartq test`: `dartq flutter test …`, `dartq
fvm flutter test …` and the `flutter` shim's `flutter test …` run as
`dartq test --flutter …`, and `dartq fvm dart test …` and the `dart`
shim's `dart test …` run as `dartq test …` — result replay, grouped runs
and the job gate included, arguments verbatim, the stock runner's output
and exit code. The engine runs the flutter/dart binary the face itself
resolves (`dartq fvm …` the fvm chain; the `build_cache.flutter` pin and
`DARTQ_FLUTTER`/`DARTQ_DART` keep their precedence). A line the engine
cannot reproduce (devices, `integration_test` suites, coverage, non-VM
platforms, `--help`, unknown options, …) runs through the face's previous
route — the build cache for the flutter faces, the stock dart otherwise —
after one `dartq: delegating to … — <reason>` line on stderr.

Caps live in `dartq.yaml`: `cache.size_limit_gib` bounds both analysis
stores (snapshots and content store; each defaults to 10 GiB), and
`build_cache.budget_gb` bounds the build cache (default 16 GiB). The
analyze and daemon `--cache-size-limit` flag overrides the content cap for
the run that arms it. Config resolves in two tiers: a global
`~/.dartq/dartq.yaml` supplies machine-level defaults and the project's
`dartq.yaml` wins key by key (`build_cache` and `generated` merge per key
inside the section; `contexts`, `packages`, `memory`, `cache` replace the
whole section). The global file is read-only to every face — a project run
never writes it.

## Performance

Measured numbers only, faces labeled where applicable, from the recorded
round-1 evidence base; the dedicated dartq-vs-oracle wall-clock rerun and
further analyze-face numbers land with the 1.0.0 release gate chain — final
numbers re-verified at release:

| Measurement | Result |
| --- | --- |
| 100k-tier generated corpus (99,598 files, ~5.4M LOC), cold full analysis | dartq ≈6.7 s vs the oracle's single-round 632.9 s (≈95x); peak RSS 616 MB vs the oracle's ~4.17 GB (round-1 baseline, pre-memory-wave; re-derived at the release gate) |
| Same corpus, peak RSS detail (analyze face; round-1 baseline, pre-memory-wave — re-derived at the release gate) | 616,112 KiB total (14,567 KiB per 100k LOC) |
| 10k-tier corpus (9,898 files), cold analysis | dartq ≈1.05 s (≈32x the oracle's cold run) |
| Small corpus (the m0 differential corpus as measured: 279 files, 25,275 LOC; the corpus has since been reorganized): incremental edit latency over a 240-step manifest, resident in-memory overlays | resident p50 3.5 ms / p95 6.08 ms / p99 10.7 ms, vs a 57.8 ms warm-engine full-pass baseline and a 600 ms oracle hot median (p95 ≈ 98.7x the oracle rerun) |
| Check face, clean corpus: machine-output bytes | dartq emits 0 bytes vs the oracle's 435,207 bytes (savings ratio 1.0, by design for the scan+parse-only face) |
| Scanner micro-benchmark, single-thread tokenization | 245 MB/s |

Design targets (budgets from the charter, not claims): ≥ 10x faster than
`dart analyze` end-to-end as the shipping floor, 100x–1000x on cold
analysis of large repositories, 1000x+ on incremental re-analysis after
small edits.

## Architecture

One-way layering, one crate per concern. 23 `dartq-*` workspace crates,
plus the SDK-face generator (`tools/sdk-faces-gen`). Status = what ships
through the CLI/daemon faces today:

| Layer | Crate | Role | Status |
| --- | --- | --- | --- |
| Foundation | [`dartq-source`](crates/dartq-source) | Content-addressed source storage: `ContentId` (blake3), source store, `FileId`, locators | landed |
| Foundation | [`dartq-language`](crates/dartq-language) | Feature registry generated at build time from the SDK's `experimental_features.yaml`; `LanguageVersion` / `FeatureSet` resolution | landed |
| Foundation | [`dartq-diagnostics`](crates/dartq-diagnostics) | Stable diagnostic code registry and `machine` / `json` writers byte-compatible with `dart analyze --format=machine` | landed |
| Foundation | [`dartq-schema`](crates/dartq-schema) | Versioned machine-readable JSON output schemas (frozen v1) + CI validator | landed |
| Frontend | [`dartq-scanner`](crates/dartq-scanner) | Full Dart 3.15 tokenizer: single pass, no backtracking, `@dart` version-comment window, error recovery → linear token table + syntax diagnostics | landed |
| Frontend | [`dartq-parser`](crates/dartq-parser) | Fault-tolerant recursive-descent parser for the full Dart 3.15 grammar: token table in, parser-event stream out | landed |
| Frontend | [`dartq-ast`](crates/dartq-ast) | Compact arena AST: nodes reference token ranges, spans derive from the token table (byte + UTF-16) | landed |
| Environment | [`dartq-pub`](crates/dartq-pub) | Consumers for pub's resolution artifacts (`package_config.json`, `pubspec.yaml`, `pubspec.lock`), workspace discovery, freshness, resolved package graphs; no version solving | landed |
| Environment | [`dartq-package`](crates/dartq-package) | Typed package-identity model consumed by resolution, composed on `dartq-pub`'s artifacts | landed |
| Environment | [`dartq-sdk`](crates/dartq-sdk) | SDK metadata: `libraries.json` loading, identity, `dart:` library surface, target/platform scoping | landed |
| Semantics | [`dartq-types`](crates/dartq-types) | Type system M1 surface: ten-shape type skeleton, nullability dimension, canonical interning, subtype / assignability, least upper bound | landed |
| Semantics | [`dartq-resolution`](crates/dartq-resolution) | URI, import/export/part, and conditional-import resolution with namespace computation | landed |
| Semantics | [`dartq-semantic`](crates/dartq-semantic) | Semantic graph (element/reference/symbol arenas) plus the semantic diagnostic fold: `undefined_*`, `wrong_number_*`, the part family, duplicate definitions, dead code | landed |
| Semantics | [`dartq-flow`](crates/dartq-flow) | Event-driven flow analysis, decoupled from the AST | landed |
| Services | [`dartq-index`](crates/dartq-index) | Reference, inheritance, and test graphs | landed |
| Services | [`dartq-snapshot`](crates/dartq-snapshot) | Persistence for analysis contexts and snapshots (atomic generation save/load) | landed |
| Services | [`dartq-engine`](crates/dartq-engine) | Runtime, scheduler, cancellation, overlay management, incremental recompute (apply → dirty-library fan-out with fingerprint reuse) | landed |
| Services | [`dartq-lints`](crates/dartq-lints) | Built-in lint registry — 279 rules: all 89 `package:lints` rules (34 core + 55 recommended), the 4 diagnostic mirrors, the 14 removed-registry no-ops, and 172 further SDK rules — wired into the analyze face | landed |
| Services | [`dartq-plugin`](crates/dartq-plugin) | Plugin system: protocol v1 (frames, codec, handshake, manifest) plus the enforced runtime — discovery, spawn, isolation budgets | landed |
| Interface | [`dartq-ai`](crates/dartq-ai) | Agent-facing queries: impact, explain, compatibility, fix | landed |
| Interface | [`dartq-commands`](crates/dartq-commands) | Per-command cores shared by the CLI and daemon faces: plain parameters in, typed results out — no parsing, printing, or exit codes | landed |
| Interface | [`dartq-cli`](crates/dartq-cli) | Command-line entry point | landed |
| Interface | [`dartq-daemon`](crates/dartq-daemon) | JSON-RPC daemon over stdin/stdout: turn batching, overlay edits, plugin host, `dartq/*` methods, `dartq/diagnostics` pushes | landed |

`crates/dartq-plugin-host/` is the host-side Dart package of the plugin
protocol and is not part of the Cargo workspace.

## Differential Testing

The correctness basis is differential: dartq's results are compared against
the official analyzer (`dart analyze`) as `(severity, code, file)` entry
sets. Cases are extracted from the pinned Dart SDK, and real-world
projects are analyzed straight from the local pub cache (never vendored):
`conformance/realworld.toml` lists the packages and exact versions the
conformance runner drives (`analyzer`, `archive`, `args`, `bloc`,
`collection`, `dio`, `drift`, `html`, `http`, `intl`, `meta`, `path`,
`petitparser`, `riverpod`, `url_launcher_android`, `webview_flutter_android`,
`xml`). Every gate holds the full-parity bar — Jaccard 1.0 per face and
severity, with residuals passing only via individually adjudicated pinned
exemptions — against the oracle of record.

## Oracle Baseline

`tests/bench/oracle_baseline.sh <target-dir> [rounds]` measures the oracle
itself: wall-clock time and peak RSS of `dart analyze --format=machine`
over N sequential rounds (default 5; round 1 is "cold", rounds 2..N are
"hot"), plus corpus scale (files / LOC / bytes). One JSON object per line,
one per round plus a summary record. Run it before and after performance
work to keep comparisons honest — dartq budgets are stated relative to
these numbers.

## Versioning

- The CLI binary follows semver; the workspace version is `1.0.0`.
- Machine-readable outputs carry `schema_version`. The frozen v1 contract
  and its evolution rules (breaking change ⇒ major bump; additive fields
  stay in-major and force the schema document to move first) are specified
  in `dartq-schema`'s crate docs (`crates/dartq-schema`). The diagnostics
  envelope deliberately keys its contract `version`, not `schema_version`,
  for byte parity with `dart analyze --format=json`.
- `dartq.yaml`'s optional `version` key is currently `1`; any other value
  is rejected with a usage error.
- The on-disk snapshot format is internal to the engine — not a published
  contract.

## Limitations

Honest state of the 1.0.0 tree:

- Semantics are pinned to the Dart 3.13.1 oracle: syntax features that
  newer SDKs ship behind experiment flags are diagnosed, never silently
  accepted.
- The daemon serves dartq's own JSON-RPC face (the `dartq/*` methods,
  `dartq/sync` edit reports, `dartq/diagnostics` pushes, `dartq/cancel` —
  see [Daemon](#daemon)); it is not a language server and speaks no LSP —
  no `textDocument/*` or lifecycle frames exist.
- The semantic diagnostic tier is scoped to the families the diagnoser
  implements (undefined identifiers and members, wrong-number-of-arguments
  and -type-arguments, the part/part-of family, duplicate definitions,
  class-modifier decisions, dead code); its parity is what the
  frozen-code M1/M2/M3 differential gates assert, and the recorded
  evidence is refreshed by the release gate chain.
- Without an `analysis_options.yaml`, dartq enables no lints — the oracle
  posture; the rule set is entirely options-driven.
- pub faces consume pub's resolution artifacts; there is no version
  solving — run `dart pub get` to produce
  `.dart_tool/package_config.json` first.
- `analyze --format=human` is a convenience view, not a differential
  face — its layout may change freely.

## Publication

dartq is not yet published to crates.io — build from source. Publication
is the deliberate destination, and the tree is prepared for it: one
workspace-level version/license declaration, frozen v1 output schemas
behind `schema_version`, and a committed `Cargo.lock` for reproducible
builds.

## Development Gates

```bash
scripts/ci.sh              # serial per-crate gate: cargo fmt --check,
                           # clippy --all-targets -- -D warnings, the
                           # registry-drift pins, then the doc
                           # gate (rustdoc -D warnings)
scripts/ci.sh --check-only # fast mode: cargo check per crate only
```

The CI loop walks the workspace members (fixture/test-only members
skipped), one crate at a time, and stops at the first failure naming the
crate. Concurrency stays under the workspace job cap —
`.cargo/config.toml` pins `jobs = 2`; the script passes no `-j`.

The 1.0.0 release harness (`scripts/release.sh`) runs the suite chain in
order — the M4 suites plus the schema-freeze sweep → `ci.sh` — one
subprocess at a time, each with its own evidence directory under
`target/evidence/`, and executes the resident engine bench under the RSS
watchdog with `--run-bench`. Coverage floors and runners live
alongside (`scripts/coverage-floors.tsv`, `coverage-run.sh`,
`coverage-gate.sh`).

## Third-Party Notices

Reference checkouts of upstream sources (the Dart SDK, pub, and
rust-analyzer repositories) are local development references used for
semantic grounding and calibration only. They are not part of the source
distribution, are never modified, and are not required to build or use
dartq.

## License

Licensed under either of Apache-2.0 or MIT, at your option:
[LICENSE-APACHE](LICENSE-APACHE) · [LICENSE-MIT](LICENSE-MIT).
