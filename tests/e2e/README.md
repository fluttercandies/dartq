# dartq e2e suite — process-level verification of every CLI verb

One command, after building the release binary:

```bash
cargo build --release -p dartq-cli
tests/e2e/run.sh
```

Exit status is 0 only when every leg passed. Evidence — each leg's
stdout, stderr and exit code, plus the MCP conversation logs — lands
under `target/evidence/e2e/`. Scratch package trees are generated under a
fresh temp root per run and removed at exit; the suite runs with an
isolated `XDG_CACHE_HOME`, so the session registry, the L3 content store
and the test-result cache never touch the invoking user's caches.

## What it covers (and why it exists this way)

`analyze` already has systematic flag-parity coverage and `test` the
byte-parity gates; this suite covers everything else at the process level — the newer verbs and
the cross-verb situations their unit tests can't see (real detached
processes, real unix sockets, real `git worktree add`, real `dart pub
get`, kill -9 takeovers, concurrent CLI users).

| Family | Legs (each asserts output contract + exit codes) |
| --- | --- |
| `01-packages` | nested checkout + real `git worktree add` linked tree + stale gitdir pointer as `BOUNDARY` rows; two universes side by side; plain copy; fresh clone (unresolved + hint); broken pubspec (`NOTE` row); orphan workspace member (navigation error + note); bare tree usage error |
| `02-session` | start → attach (same pid) → status → stop (process, socket, state gone); two concurrent sessions in two checkouts; `kill -9` stale-socket takeover; LRU eviction past the 5-session cap (data-driven: the evicted root is read from the `evicted` row) + cold recovery; read-only checkout degrades to `standalone` with a stated reason |
| `03-events` | `events session` cursor pagination (`--limit`/`--since`, seq monotonic) over a really-served session; `events progress` on an 800-file tree (files scanned, cursor, current package); a test run's handle through the MCP tools (run → status poll → events) on the real SDK |
| `04-resolve-complete` | `resolve` DECL (7 fields) / REF (13 fields) / MISS at symbol, declaration, past-end, inside-string cursors; `complete` PREFIX/CAND rows and the empty set inside a string; malformed selectors |
| `05-compat` | two-plus SDK-shaped roots (fake minimal layouts): grant-less axis incompatible with `first_failure`, grant-carrying axis compatible, broken root an isolated `sdk_unavailable` row; no-axis usage error |
| `06-fix-rename` | `fix` applies the unused-import removal and re-analyzes clean; changed-under-us refused as `stale` with the concurrent bytes surviving (the edit keeps every anchor intact and makes the import used: only a whole-text comparison refuses it); `rename --write` rewrites both files; `rename` refuses outside-workspace edit sets |
| `07-mcp` | initialize handshake → initialized → ping → `tools/list` (≥20 tools, every description states use/non-use) → real `tools/call`s (analyze, query, events, rename — the rename stays dry-run) → progressToken bookend notifications → unknown-tool `isError` → workspace-status resource → unknown method `-32601` → clean EOF shutdown; read-only tree degrades with the reason; unresolvable dir usage |
| `08-cross` | an edit between two commands seen by the next command (both directions, one-shot and resident — no stale diagnostics); two concurrent CLI users on one worktree (both succeed, byte-identical output); a live session across a real `dart pub get` that adds a path dependency (session survives, the next `packages`/`analyze`/resident analyze sees the new universe) |
| `09-exit-codes` | the analyze severity ladder 0/1/2/3 (severity remapped hermetically through `analysis_options.yaml`, plus `--fatal-infos`/`--no-fatal-warnings`); usage (64) spot checks across analyze/query/explain/impact/compat/rename/session/events/fix/mcp and the top level; version faces |
| `10-debug` | the `debug` verb group: the proxy tiers over a really-served session (`[]` verbatim, the selector-free `NO_SESSIONS` miss, the explicit `-s`/`--session` `NO_SUCH_SESSION` miss as one `-32001` JSON line at rc 1, the retired `--sessionId` and bad words at 64); auto-attach from a SUN_LEN-relocated long-path worktree and from a pub-workspace member subdirectory; with the real SDK, the full dart launch loop driven with no session selector — paused-on-start takeover, breakpoint hit, frame evaluation, step-over, exception-pause, hot reload (edit → `v2` observed in `debug output`), cursor-paged events, detach (ws URI returned, program alive) → re-attach + second launch → the selector-free `AMBIGUOUS_SESSION` listing both candidates → `-s`/`--session` stops with zero orphan processes |
| `13-orphans` | `kill -9` of the resident analyze daemon (analysis server + plugin host), of a `dartq test` run and of a `dartq flutter` wrapper (fake flutter): every descendant exits within 2 s; a guard killed alone is restarted and its successor reaps; with the guard killed too, `doctor processes` lists the orphan, `--kill-orphans` and the next command's startup sweep reap it; `kill -9` of a session daemon leading a shell job's group (`dartq … \| tee`) spares the job's other members |
| `14-gate` | the job gate under `max_concurrent: 1` (real SDK): two worktrees analyzed in turn, three rounds each — no resident is released, rounds 2 and 3 answer round 1's bytes in ≤ 1 s, and a ledger sampler never sees more than one job running |
| `16-pinned-inputs` | daemon-less runs (macOS, real SDK, a scratch `PUB_CACHE` and a clone of the SDK) after in-place edits of a hosted and a git package in the pub cache, a path dependency outside the repository and the SDK's `dart:math`: library-cache and answered-turn-record runs both report `dart analyze`'s rows and exit tier, an unchanged tree still hits; a live server restarts when a pinned file moved; an edit made and undone during the analysis (bytes, size and mtime put back) writes no entries, with the event history and without |
| `17-test-faces` | every forwarding face's `test` line (`dartq flutter test`, `dartq fvm flutter test`, `dartq fvm dart test`, the `flutter`/`dart` PATH shims): hermetically over fake tools, a line the engine cannot run (coverage, `-d`, `integration_test`, `-p chrome`, unknown options) reaches the face's tool verbatim with its exit code and one `delegating to … — <reason>` line, and a non-`test` line never enters the engine; with the real SDK, a green and a red suite print the stock runner's stdout byte for byte with its exit code, carry the engine's `--stats` line, and a rerun replays |
| `18-unseen-inputs` | one live resident daemon (real SDK) against `dart analyze` after changes no event announces: a `flutter.assets` file and a `path` dependency's folder deleted and put back, the missing asset's folder closed (`chmod 000`, then `100`) and opened again, a linked file's target outside the tree edited, a file with a second hard link outside the tree (made before the daemon started, or while it runs) written in place through that name, a dangling folder link's target created with Dart files, an options include reached through a folder link edited inside the tree, retargeted outside it and edited there |
| `19-early-answer` | one live resident daemon (real SDK) against `dart analyze` while a file switches between two states it already analyzed (and a hard-linked file is written through its name outside the tree): each switch is answered from the library cache ahead of the server's settle, the settled answer matches the early one, two clients asking at once after a switch both get the oracle's rows, and an entry injected into the library cache that answers early is reported as a bug when the settle contradicts it, dropped, and never answers again (`--stats` counts it), and a settle that fails after an early answer (the server stopped before the switch, killed after the client returned) leaves the client that answer alone, restarts the server and answers the next ask right |
| `22-plugin-targets` | a pub workspace whose root options configure a local path plugin (beside an excluded folder, a severity override and a lint): the workspace root, a member, a folder inside a package, one file, several targets at once and the `--scope` tiers each print `dart analyze --format=json`'s bytes and exit tier — the plugin reporting only where a context `dart analyze` builds for the targets holds the options file — cold, warm, after an edit and daemon-less, with the plugin sidecar on and off |
| zero-orphans | the #2583 rule: no `dartq session serve`, `dartq mcp` or `dartq test` process outlives the suite |

## Hermetic vs dart-toolchain legs

Everything runs against generated trees plus minimal SDK-shaped roots
(the same stub-SDK shape the daemon/session fixtures use), so the engine
tier needs no Dart toolchain. Three legs additionally exercise the real
world: the MCP test-run handle, the SDK-symbol rename refusal, and the
`dart pub get` cross-situation. They need a real Dart SDK — the fvm
default, or `DARTQ_DART_SDK=<sdk-root>` (the same convention as
`scripts/cli-parity-matrix.sh`). Without it those legs report `SKIP`
(and only those); the suite still gates everything else.

## Conventions

- Shell, not Rust integration tests: this repo's process-level
  verification convention is gate scripts driving the release binary
  (`scripts/*.sh` → evidence under `target/evidence/`); spawning
  daemons, killing pids, racing edits and driving MCP stdio are natural
  there, and the suite adds no compile time to `cargo test`.
- One MCP stdio client (`lib/mcp_driver.py`) drives every MCP
  conversation: scripted JSON-RPC lines, response correlation by id,
  retry-until support for async answers (test runs), and a response
  deadline so a wedged server fails a leg instead of hanging the suite.
- The tracked fixtures under `tests/testface/` are reused where they
  exist (the test-run leg copies `dart_pkg`); everything larger is
  generated per run.
- Fixture builders and assertions live in `lib/common.sh`; `wf`,
  `make_pkg`, `make_stub_sdk`, `gen_files` mirror the shapes the
  upstream unit fixtures use.
