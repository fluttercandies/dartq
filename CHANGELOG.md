# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.41] - 2026-12-28

### Fixed

- A small context's first ask runs beside its plugin host build only
  where `dart analyze` already holds a reusable AOT snapshot of the
  context's plugins; on a fresh machine it waits for its own host, as
  0.1.40 did, so the edits after it stay in place instead of re-running
  the whole analysis.

- `dartq analyze <folder>` over a dot-named folder, or a folder below
  one, inside a package a pooled resident daemon already serves (for
  example `dartq analyze .hidden` after `dartq analyze .`) printed no
  diagnostics and exited 0: the pooled server over the package, whose
  walk skips dot-named folders, answered for it. `dart analyze .hidden`
  analyzes the folder it is named; such a target now runs its own
  analyzer, as one an exclude glob of the package matches does.
- `dartq ide enable` no longer ends with `next: nothing` when it left an
  IDE alone (a `dart.analyzerPath` of the user's own, a missing Dart
  extension): the skipped line above it says what to do.
- `dartq analyze .` printed the rows of files that an exclude glob
  matching a folder (`lib/gen`, `lib/g*`) leaves out of `dart analyze .`:
  the resident server overlaid every Dart file under its roots, and an
  overlay makes the server analyze a file its walk skipped. Such files
  get no overlay, and a change to one restarts the server.
- A daemon-less ask over a tree whose library-cache memo outlived its
  facts table (`dartq cache gc` evicts the older file first) missed every
  time and started a daemon that never wrote the table back. The "no
  facts of the tree" shortcut now fires only when neither file exists.
- `dartq analyze <file>` outside a git repository never wrote its
  library-cache pack (the cache's base was the file itself, which no row
  can name), so every daemon-less ask of the file started a daemon. The
  base is now the file's folder.
- An edit of a single-file target with analyzer plugins counted as an
  overlay the server's walk skips, and restarted the server.
- A library-cache load that one file moving under its read failed kept
  none of the facts and hashes it had read, so the next load read every
  file again: an ask right after an edit and its revert waited 4.4 s for
  it on a 26,000-file workspace. Every read that held is kept.
- Each folder of a pub workspace outside a git repository kept a
  library-cache facts table of its own over the whole workspace, and
  read and parsed all of its files on the folder's first ask. The
  folders of one workspace share one table.
- A plugin host stopped right after a cold analysis of a large workspace
  was killed by a 2 s shutdown grace before its result entries and byte
  store reached disk, so the next cold start recomputed them. The grace
  is 30 s, a host stopped mid-session shuts down on a thread of its own
  so no ask waits for it, and the daemon and the IDE proxy wait for those
  shutdowns before they exit.

### Changed

- A daemon-less `dartq analyze <folder>` over a folder never asked
  before no longer loads the whole tree for a library-cache lookup that
  cannot hit. Single-root targets share one pack of the library cache,
  so the missing-pack shortcut never applied to them; a tree with no
  facts table now takes the same shortcut, and the daemon loads the tree
  beside the analysis. On a 23k-library workspace the first run over a
  feature package's `lib` takes 9.2 s (was 10.1–13.2 s; `dart analyze`
  8.2 s).
- The plugin host's byte store hands its writes to an isolate of its
  own and skips upstream's full store scan while the store cannot be over
  its cap; result-cache stores run once the settle answered instead of
  inside the analysis. A cold `dartq analyze .` of a 23,000-library
  workspace with an analyzer plugin took 158 s where `dart analyze .`
  takes 130 s; the two stores cost the host 94 and 8 of its CPU seconds.
- A daemon's first ask over a folder no longer competes with work that
  can wait. The library-cache load that keys its entries reads beside the
  analysis only the Dart files its facts table does not know (up to
  1,000), and does the rest once the main server settled (a 90-file
  folder's server time was 8.8 s beside the whole load, 4.4 s alone); the
  disk budget pass (360,000 stats on a large workspace) runs at the
  daemon's next idle moment.
- A resident server no longer overlays the files it reads at its start:
  it reads them from disk, as `dart analyze` does, and a file gets an
  overlay once an edit hands it over. Overlaying them cost a second
  analysis of every file (`changeFile` on unchanged bytes): 0.4–1 s of a
  1,800-file folder's first ask, or 62 s of the next ask on a
  26,000-file workspace when pushed past the reply. A file that moved
  between the server's read and the next ask's check is overlaid then,
  and the deletion of a file without an overlay is taken in place.

- A daemon's first ask whose analyzer-plugin host is not built yet no
  longer waits for the build where the plugins run quickly in its own
  server: over a context of up to 2,000 Dart files the server runs them
  itself, as `dart analyze` does, while the host builds and runs its
  first analysis beside it (the build steps at the lowest CPU priority).
  Once the host is up and the daemon idle, a server under the sidecar's
  overlay takes the host over with every change since, and writes the
  library-cache entries of the tree it settled. On a fresh cache the
  first ask of a file in a 47-file package takes 4.5 s (was 17.0 s;
  `dart analyze` 4.3 s), and an edit after the switch 0.17 s. An edit
  made while the host still builds restarts the server that runs the
  plugins, as `dart analyze` would. A larger context's first ask still
  waits for the host: its plugins take longer in the server (33.2 s
  against 28.3 s on a 26,200-file context).
- A daemon-less ask with no answered-turn record under its cache and no
  library-cache pack to look a load up in no longer walks the tree in
  the client: no lookup can hit, and the daemon walks it once.

### Documentation

- The README describes the analyze face the CLI ships: the `lon`,
  `json` and `text` formats (no `machine` or `human`), no
  `-v`/`--verbosity` on `analyze`, `check` and `compatibility` as hidden
  spellings, and the SDK discovery chain.

## [0.1.40] - 2026-12-27

### Fixed

- The Windows build: the resident `dartq analyze` path's plugin-root and
  pooled-context reads are unix-only like the rest of that path; on
  Windows `dartq analyze` still runs `dart analyze` per run. CI now checks
  the release binary on Windows on every push.
- The release workflow cross-compiles the macOS arm64 binary
  (`aarch64-apple-darwin`) on the Intel `macos-15-intel` runner: the
  hosted arm64 pools (`macos-latest`, `macos-15`) left the job unassigned
  until it was cancelled, which skipped the release. Each build is capped
  at 45 minutes. 0.1.39 was tagged but never released; its changes ship
  here.

## [0.1.39] - 2026-12-23

### Changed

- Upgrading dartq keeps the library cache's facts table (each file's
  directives and API signature) when the code that computes them — the
  scanner, the parser, the language feature table and the signature —
  is unchanged: the table is keyed by a facts version instead of the
  binary, and a test pins that code's digest to the version, so changing
  it without a bump fails the build. Only the package-config verdicts the
  table also keeps are still the binary's own. On a 22k-library
  workspace the first `dartq analyze <file>` after an upgrade takes
  0.82–0.89 s (was 5.4 s, 4.45 s of it reloading the table; `dart
  analyze` 1.6 s), with the same bytes.
- A resident daemon whose analysis server runs no analyzer plugins no
  longer waits a fixed 2 s when a request gives the server nothing to
  analyze — a root its roots already cover (`dartq analyze lib` after
  `dartq analyze .`), an edit to a file no analysis context knows. The
  server's answer to a `server.getVersion` sent behind the request now
  proves it idle: on a small package `lib` or `test` after `.` take
  40 ms (were 2.06 s; `dart analyze` takes 0.7–0.9 s), on Dart 3.11,
  3.12 and 3.13 alike, with the same bytes.
- A first run with no library-cache entries for its roots no longer
  loads the workspace's facts table before the analysis starts. With no
  pack of the served shape on disk no lookup can hit, so the run without
  a daemon skips the load, and the daemon loads the capture its entries
  are written under on a pool of half the cores while the server
  analyzes; the entries are still written only when the tree's event
  history shows it held still through the analysis. The entries are
  written on a thread of their own once that load is done, so the next
  request no longer waits for the load and the write after the reply: a
  second ask sent right after a member's first file took 4.4–4.9 s and
  now takes 0.15 s, what it takes once the daemon is idle. On a
  22k-library workspace with every cache cold (the analyzer's byte store, the plugin
  host's, dartq's own), a member's first file takes 2.4 s (was 6.2 s;
  `dart analyze` 4.3–4.5 s under the same cold store) and a file with a
  large import closure 20.7 s (was 22.8 s; `dart analyze` 36–37 s).

- `dartq analyze <file>…` over Dart files whose context runs analyzer
  plugins shares one resident analysis server per context: library files
  of one analysis context (the same context root, options file and
  package config) join the server that holds the others, its plugin host
  following them, where each new file
  set started a daemon and an analysis server of its own and waited for
  memory booked at the workspace's largest recorded peak. On a pub
  workspace of 22k libraries with plugins, five files of five packages in
  turn take 13 s for the first and about 4 s for each next one under one
  server (were 35–48 s each, with up to three servers; `dart analyze`
  takes 15–34 s per file); the answers stay `dart analyze <files>`'s. A
  part keeps to a server of its own: its plugin rows come from its
  library's run, which a server holding the library would add. On Dart
  3.12, so does a file the context root's walk excludes (an
  `analyzer: exclude:` glob, a dot-named folder): the server runs the
  plugins over it, and in the shared server it restarted the server for
  every next file. A daemon's first server start books memory by its
  tree's Dart source size, as later starts do, instead of the largest
  analyzer peak of any workspace.
- The plugin sidecar takes the plugins off the analysis server, as for a
  context root's own `plugins:` section, where the context's options file
  takes them from the one file of its `include:` chain that configures
  them — a pub workspace member whose `analysis_options.yaml` includes
  the root's: the main server reads that file without its `plugins:`
  section, and the host runs them over the files as `dart analyze` does.
  Such files ran the plugins in the analysis server, restarted for every
  new set of files. On a 22k-library workspace a member's file now takes
  1.1 s on a fresh daemon and 0.9 s for the next file of the member
  (`dart analyze` 4.4 s and 4.7 s; were 4.8 s each, the server
  restarted), and the first file of a member with a larger import
  closure 4.5 s (`dart analyze` 23 s; was 14.3 s). The IDE route still
  leaves such plugins in the IDE's server.
- An edit answered by a live daemon whose plugin host runs no longer
  waits for the host to re-check every analyzed file against the
  options' `exclude:` globs: a context root's answer for a path never
  changes, so the host keeps it. On a 22k-library workspace an edit
  followed at once by `dartq analyze .` takes about 75 ms (was about
  620 ms). A library cache save still being written when the next
  reply's is due skips that save rather than holding the next ask.
- The IDE route survives new, deleted and renamed Dart files: a query pins
  each file that appeared or vanished since the IDE's analysis server took
  it in, adding it to its context itself instead of waiting on the server's
  own file watcher, and answers again. Only a non-Dart file the IDE
  server or `dart analyze` reads changing still refuses for the session's
  life — an `analysis_options.yaml`, `pubspec.yaml`,
  `.dart_tool/package_config.json` or Blaze `BUILD` file, a data-driven fix
  file, a file an options file includes, and an `AndroidManifest.xml` when
  the options enable `chrome-os-manifest-checks` — and the refusal names
  it; `dartq ide status` and `--stats` then say to restart the IDE's
  analysis server. The YAML and manifest copies a build writes no longer
  refuse, and an options include outside what dartq watches (and outside
  the pub cache and the SDK) refuses from the start.
- A run no longer waits for an IDE still in its first analysis when a
  resident daemon whose live analysis server holds its roots is up — its
  own or the pooled one: the daemon answers. Otherwise the runs of one IDE
  session share one wait of up to 10 min at a terminal and 90 s without
  one (agents, CI; was 150 s per run) — said at the start and once a
  minute, wall-clock, the IDE's answers included — and stop waiting the
  moment the IDE answers, refuses for another reason or goes away. Once
  the session's wait ran out, or a run waiting was killed, later runs of
  that session analyze on their own at once.
- The IDE route refuses for the session's life when the files
  `dart analyze` sees may differ from the IDE server's: a symbolic link to
  a folder that holds a Dart file or an analyzer input, a Dart file that
  appears or vanishes as, below or through a symbolic link, or a
  case-only rename on a case-insensitive file system (or one between
  Unicode normalizations). The refusal names the link or the file; only
  the rename's suggests restarting the IDE's analysis server. Links into
  trees of neither — a macOS build's framework `Versions/Current`,
  CocoaPods headers, `node_modules` — no longer refuse, nor do two Dart
  files whose names differ only by case where the file system holds both.
  A dangling link answers while it dangles and refuses once its target
  appears with a Dart file; an edit of a linked file's target is pinned
  like any edit. An options include reached through a symbolic link to a
  folder refuses from the start.
- A Dart file deleted and created again, or replaced by a rename, is
  pinned at once. On Linux, where the IDE server's watcher hands a lone
  deletion on through a timer, a pin of a changed or moved file first
  waits for one server round trip, past which that deletion is queued
  ahead of the pin; macOS needs none. A file recreated under its old inode
  with its size and mtime kept is pinned too (its ctime moved). The IDE
  route refuses on platforms other than macOS and Linux, whose server
  file watcher polls.
- The IDE route rebuilds language-server diagnostics through a code table
  generated from each Dart 3.11, 3.12 and 3.13 release's diagnostic
  registries (`lsp-codes-gen`), so a code no resident analyzer has
  reported yet no longer refuses the query, and no resident analyzer is
  started to learn it.
- Pins for many files at once are written in chunks, so the IDE's own
  messages are not held up behind them.
- `dartq ide status`: the `shape_changed` field is now `inputs_changed`
  (a non-Dart analyzer input changed), and `moved` counts the Dart files
  that appeared or vanished and wait for their pin.
- A refusal the query would meet after the first analysis (an unsaved edit,
  a changed analyzer input) is answered at once instead of after the wait,
  and every refusal that holds whatever the query would pin — the first
  analysis included — is answered without queuing behind another query's
  settle.
- A resident daemon (pooled or not) whose roots the IDE answered for since
  its last answer idles out after 5 min instead of its configured idle
  time.
- `dartq ide status` lists a `next` step for each refusal the user can act
  on, and `--stats` appends it to its `ide not used` line.
- The IDE SDK matrix: the live tests' skip audit reads skips where
  `--nocapture` prints them, passes a run that skips nothing and counts
  the plugin sidecar's line gate as a version gate; on a
  case-sensitive file system the path-identity test checks that two names
  differing by case answer instead of skipping; `ide_proxy_signals` runs
  on 3.11 without a sidecar; a parity step on a line refused at the
  version gate whose answer differs from `dart analyze` just as dartq's
  own does with the integration off is a warning, not a failure; the
  upstream facts read on 3.13.7 are recorded.
- `scripts/release.sh` runs every build, suite and bench child under an
  RSS watchdog of its own (`scripts/lib/rss-watch.sh`, macOS and Linux)
  instead of an optional wrapper outside the repository: past its cap
  the child's whole process tree is killed (exit 137), its exit code is
  passed through otherwise, an interrupted harness stops the child with
  it, and each child's log, with its peak RSS and exit code, lands in
  `target/evidence/release/`. The bench's cap is 4 GiB (it was given in
  bytes where KiB are read).
- A live resident daemon answers an edit that brings the tree back to a
  state it already analyzed (switching a file between two versions, a
  branch switched away from and back) from the library cache as soon as
  it has loaded the tree, instead of after its analysis server and plugin
  host settle; they still settle, and the library entries are written
  from the settled server as before. It answers early only when the
  server takes the edit in place: never on a restart of the server, a
  server that runs analyzer plugins itself, a plugin host that rebuilds
  or whose plugin code reads what the host cannot record (the clock, the
  environment, processes, the network, randomness), or an ask that runs
  the idle verification walk. The events log names each early answer and
  whether the settled answer matched it.
  A settled answer that differs from the early one is reported as a bug:
  the events log says how the two differ, the library cache entries of
  that tree are dropped (and written afresh from the settle) along with
  the answered-turn record of the same key, so they never answer again,
  and `--stats` warns with the count over the daemon's life. Answers that
  differ while the tree moved since the ask's check (an edit racing the
  settle, which the server may have read) are no verdict: the events log
  says so, and nothing is dropped or counted.
- A live resident daemon's ask re-stats the pinned inputs (the pub-cache
  packages and the SDK's `lib/`) without listing their folders again:
  a folder whose mtime, ctime and inode still hold has the entries it
  had, so only its recorded files are re-stat'ed (a folder changed in the
  last 3 s is listed again, for file systems that stamp in whole
  seconds). The daemon-less restore re-stats the recorded
  files while it waits for the event history instead of after it.
- A daemon-less `dartq analyze` over a 23k-file workspace with 12k pinned
  files answers from the library cache in 66 ms instead of 0.1.38's
  157 ms, and from an answered-turn record in 41 ms instead of 100 ms
  (medians of 20 alternating runs each). A resident daemon's ask over an
  unchanged tree takes 29 ms, as 0.1.38's 31 ms (the median of five
  rounds of 20 asks), though it now also re-stats the 12k pinned files
  (16 ms of it), which 0.1.38 never checked. The items below are where
  the time went.
- The daemon-less restore no longer waits now and then on a late
  delivery of its own canary. A history stream receives an event the
  system logged after the stream started only behind its history, at
  times hundreds of milliseconds late, while a live stream receives it
  at once: the canary is now written under a live stream too, and once
  that one saw it a second replay starts, which finds the canary in its
  history. Whichever replay holds the whole proof first answers. The
  check that a resident daemon's restored tree stayed quiet replays the
  same way.
- A daemon-less answer lists only the pinned folders whose stamp moved
  since the last one: the folder listings are kept beside the freshness
  archive (`trees/*.pinned` in the library cache), under the same rules
  as a live daemon's — a folder changed in the last 3 s is not kept, one
  whose mtime, ctime, device or inode moved is listed again — and only
  for folders on a local file system. A file of another format or
  another dartq binary lists everything again. Over 12k pinned files in
  2.4k folders the pinned re-stat takes 17 ms instead of 50 ms. It runs
  while the event history replays, over the folders the last answer
  walked (a tree whose package configs name others walks those after
  it), and the freshness archive is written while the plugin mode is
  decided.
- A daemon-less answer from the library cache gathers what each
  `pubspec.yaml` and `analysis_options.yaml` names on disk (the
  environment the cached rows hold under) for all of them at once
  instead of one after another, and within a pubspec each string it
  names: 6 ms instead of 21 ms over 88 packages. The digests over every
  recorded and pinned file's identity hash one buffer each, on every
  core, instead of seven small updates per file (7 ms less over 41k
  files); the stamp-set digest of an answered-turn record does the
  same.
- An answered-turn record pins the digest of the stamp set it was
  rendered under instead of the set itself: a daemon-less probe compares
  one header line rather than parsing a stamps line of every recorded
  and pinned file (6.5 MB of JSON over 41k files), and a record is that
  much smaller to write. Records of the earlier format are a decode miss
  and are reclaimed like any foreign record.
- Finding the analysis root of a run started at a workspace root no
  longer loads every member's pubspec: a root met first is the root
  whatever its members hold (8 ms of every run over 82 members).
- Rendering a library-cache hit cuts every aimed file's row fragments
  at once: 4 ms instead of 6 ms over 29k files.
- A library-cache probe derives the entry keys of every library and
  checks the entries it takes all at once, comparing content hashes
  without allocating, and reads the pack (5 MB of JSON) while the tree
  loads: 5 ms after the load instead of 20 ms over 23k libraries. The
  miss it reports is the first one a check in library order meets.
- The pubspecs whose asset, path and workspace reads pin a daemon-less
  answer are parsed all at once: 2 ms instead of 8 ms over 88 pubspecs.
- Deciding the plugin mode of an answer checks the nested
  `analysis_options.yaml` files and hashes the plugin packages' files all
  at once (7 ms instead of 12 ms with a dozen nested options files); the
  first failure in path order is still the one reported.
- Finding the pinned folders no longer compares each package folder with
  every other: with hundreds of packages that took 13 ms of every
  daemon-less answer and of every live check. Checking that a restored
  tree may be archived compares devices before paths (3 ms twice per
  daemon-less answer over 29k files).
- A library-cache load that follows another over the same tree keys
  only what moved since: the Dart files whose identity moved are read
  and parsed again, the cycle signatures are signed again only up the
  import graph from a file whose API or directives moved, and only the
  libraries whose units' content or cycle moved are keyed again; what
  lies beyond the walk (the environment, the package configs, every
  missing import target) is read again in full. A resident daemon keeps
  the last load in memory, a daemon-less run reads it from the cache.
  A non-Dart input edited, a file added or deleted, or a part directive
  edited loads in full as before. The keys are the full load's, field
  for field; `DARTQ_LIBRARY_CACHE_VERIFY=1` holds every such load to a
  full one and logs a difference as a BUG in the events log. One file
  edited over 23k libraries: 19 ms instead of 142 ms. The kept load
  reaches the cache once it read more than 64 files beyond the one the
  cache holds, instead of after every load (4 MB over 23k libraries).
  The cache format moved: entries written by earlier versions are not
  read.
- On macOS the job gate and the memory budget read the process table
  from the kernel instead of running `ps`: a resident daemon taking its
  job slot for an edit, which every early answer waits for, takes 1 ms
  instead of 28 ms, and every RSS sample of a running analysis is as
  much cheaper. A process the kernel does not let dartq read (another
  user's) is still measured through `ps`, and so is the whole table when
  the kernel refuses a process's parent; the list is read again into a
  larger buffer until it fits, however many processes started meanwhile.
- A resident daemon keeps the library-cache packs it last read or wrote
  (the four most recently used: a pooled daemon's shape moves with its
  roots) and answers from them while the pack file carries the identity
  it had:
  an early answer no longer parses the 5 MB pack (10 ms over 23k
  libraries), nor does the write after the settle. That write is skipped
  when every entry is already in the pack and was referenced within the
  newer half of the generations a pack keeps, instead of rewriting the
  whole pack to move the entries' generation.
- The digest a resident daemon's capture is skipped by hashes the tree
  on every core instead of one, ahead of every edit's early answer.
- A daemon-less run starts the event-history replay of its tree as soon
  as it read the archive's head, and decodes the archived snapshot while
  the replay waits for its canaries, instead of decoding the whole
  archive first; the archive is written from the tree as it is held
  instead of from a copy.
- A resident daemon writes a live server's library-cache entries after
  the reply on a thread of its own: the next run no longer queues behind
  the pinned inputs' re-stat, the second load and the pack write. The
  second load derives from the capture's instead of going through the
  daemon's facts table, and every file is still renamed into place
  whole, so a daemon that dies mid-write leaves the cache as it was. A
  run right after a reply that wrote entries over 23k libraries answers
  in 61 ms instead of 109 ms, what a run over an unchanged tree takes.

### Fixed

- A pooled daemon no longer files a cold run's tree under the key of a
  pool that grew while the run's library-cache entries were still being
  written: a file of another package joining within that window (2 s on
  a 30k-file package) made the daemon save the first package's tree as
  the tree of both, and a later daemon over both files replayed it, so
  an edit to the joined file went unseen and the answered-turn record
  answered the old rows (`dart analyze` exit 3 with
  `return_of_invalid_type`, dartq exit 0 and no rows). A tree is now
  saved only under the roots it was walked for, and only while the
  daemon still serves exactly those roots; otherwise it is not saved,
  and neither are the capture's entries.
- `dartq test`'s compact reporter prints `To run this test again: dart
  test …` when the `dart` on `PATH` is the Dart VM, as `dart test`
  does, where it printed the VM's absolute path; a Flutter SDK's
  `bin/dart`, which runs its bundled VM by path, still prints that path.
  A run handed to the stock runner starts it under the same name.
- A suite run by `dartq test`, grouped or under the stock runner, reads
  `Platform.executable` as `dart` when the `dart` on `PATH` is the VM
  that runs it, as under `dart test`, where it read the VM's absolute
  path; `Platform.executableArguments` names the same
  `--executable_name`. The runner now starts under that name, and the
  name is part of each suite's cache key, so a stored result printed
  under the old name reruns once. `Platform.resolvedExecutable`,
  `Platform.script` (a suite reading it runs under the stock runner) and
  every value under `flutter test` already matched; an e2e leg compares
  all four, printed by grouped, stock and replayed suites, with the
  stock runner's on Dart 3.12 and 3.13 and Flutter 3.47.
- `dartq test` renders the reporters of the `test_core` the run resolves
  (`dart test`) or the tool pins (`flutter test`), release by release:
  with `package:test` 1.34.0 (`test_core` 0.6.22) the `failures-only`
  reporter ends a failed run with the `Failing tests:` summary, the JSON
  reporter announces protocol 0.1.2, a run under an AI coding agent
  defaults to `failures-only`, and a failed test's output and errors in
  the `github` reporter print in the order they were emitted; from 0.6.20
  `DART_TEST_REPORTER` names the default reporter; the `github`
  reporter's groups follow each release from 0.6.17 to 0.6.21. These
  six releases were compared byte for byte against the stock runner with
  every reporter; a run on any other `test_core`, or none, goes to the
  stock runner and says why. So does a run that configures a retry (a
  `retry:` argument, `@Retry`) in any file of the project or a path
  dependency its suites reach — a part, a helper that imports
  `package:test` through a local re-export, either side of a conditional
  import: its report needs the attempt count, which no runner event
  carries.
- `dartq test` and `dartq flutter test` send a run whose `dart_test.yaml`
  configures a retry (`retry:` at the top level or in a tag's or a
  platform's settings) to the stock runner. Such a run went to the
  engine, which reported a test that passed on its retry as failed and
  exited 1 where `dart test` reports `All tests passed! (1 flaky)` and
  exits 0.
- On macOS, the RSS budget and the process-tree kill of a resident
  analyzer see a set-user-ID descendant again: a process whose info the
  kernel refuses is checked for life, and one this user may signal has
  the process table read from `ps` instead of being skipped.
- `dartq analyze --help` describes `--scope` in words where it printed
  a rustdoc link.
- A resident server shared by runs over other targets no longer reports
  rows under a folder target that `dart analyze <folder>` leaves out: a
  file analyzed before on its own (named, it is analyzed whatever
  `analyzer: exclude:` says) below a folder whose own analysis excludes
  it — by a glob of its options or a member package's, or below a
  dot-named folder — added its rows to the folder's answer, as did a
  folder analyzed before below it, under exclusions of its own. Such a
  folder target now runs on a server of its own; a file the folder
  analyzes anyway still shares the server.
- On Dart 3.12, the plugin sidecar no longer reports plugin rows
  `dart analyze` does not, or misses ones it reports, for targets where
  the official plugin isolate's collection — built over the context
  root, its rows then kept to the targets — differs from the targets'
  own: a file an `analyzer: exclude:` glob or a dot-named folder
  excludes (named on the command line, it was analyzed), a part whose
  library lies outside the targets (a generated `part of` file analyzed
  alone reported no plugin row), or a member package below more than one
  options file. Such runs leave the plugins to the analysis server, as
  `dart analyze` does; `--stats` names why. Dart 3.13's plugin isolate
  works over the targets themselves and is unaffected.
- A package resolved on its own (its own `.dart_tool/package_config.json`
  or `BUILD.gn`) inside a folder that `analyzer: exclude:` names no longer
  sends a run over the workspace to a per-run `dart analyze`: the
  analyzer's context locator does not walk into excluded folders, so the
  package is no context of the run, and an options file there is read by
  none. dartq reads the folders the same way (each options file's own
  `exclude:` list, with the analyzer's glob syntax); below a symbolically
  linked folder it reads no exclusions, as before.
- `DARTQ_DART` naming a mise shim (a link to the `mise` binary) runs and
  resolves the shim itself: the override was resolved to the `mise`
  binary, so `dart analyze` ran as `mise analyze` and dartq asked
  `mise which mise` for the SDK. An override that links to a program of
  another name is now kept as named; one that links to a `dart` is still
  resolved.
- `dartq ide enable` and `disable` no longer refuse as "another `dartq ide
  enable` or `disable` is running" when none is: a process spawned at the
  same moment keeps a copy of the lock until it starts its program. A run
  that finds the lock held now waits up to 2 s for it.
- A resident daemon no longer loses an edit when a run adds a root to its
  pool (since 0.1.38): after an edit, a run over a nested root of the
  served package (`dartq analyze lib`, `dartq analyze lib/b.dart`) or
  from a sibling worktree took the root into the pool without handing the
  edit to the analysis server, which then reported the file's previous
  rows on every run until the file changed again — and could file those
  rows in the library cache under the edited file's contents, so a later
  switch back answered them early. The edits under the roots the server
  keeps now reach it with the join, a library cache entry is written only
  from a server that took in every change up to the tree it is keyed by,
  and a server found to have missed a change restarts instead of
  answering.
- A pooled resident daemon no longer answers a root it evicted and took
  back with the files as they were when it left: the analysis server kept
  the content it had been handed for the evicted root's files, and the
  root's return never handed it again, so an edit made while the root was
  out of the pool went unreported on every run (and could be filed in the
  library cache). A change of the pool's roots now drops the server's
  copy of every file outside the roots both sets share, and a returning
  root's files are read again. `DARTQ_POOL_HOT_SECS` shortens the 5 min
  a pooled root stays unevictable after a run; it exists for tests.
- `dartq analyze` over a folder inside a package (`packages/app/lib`,
  the workspace root's own `lib`) no longer reports analyzer plugin
  diagnostics `dart analyze` does not (since 0.1.38): `dart analyze`
  runs the plugins only when a context root it builds for the targets
  holds the options file that configures them, and a folder target that
  is neither the workspace root nor a member package roots a context of
  its own, whose options come from above it. One target that builds such
  a context (a file, a member package, the workspace root) runs them over
  every target of the run, and so does dartq. Where the package the
  target lies in runs other plugins than the target, the resident server,
  its plugin sidecar, the answered-turn record and the library cache now
  serve the targets as `dart analyze` hands them to its server, the
  pooled daemon takes no root whose plugins differ from its own, and the
  IDE route refuses such targets.
- `dartq analyze` over targets whose run builds more than one analysis
  context that may run analyzer plugins now runs `dart analyze` per run,
  where it reported the plugin rows of every context, or of none: the
  official server starts one plugin isolate per context whose options
  enable plugins — a context reads them through the options map every
  context shares, so a package of its own below the workspace root, or a
  folder target beside a member package, runs the root's plugins too —
  and `dart analyze` stops at the first status that reports nothing
  analyzing, printing the rows of whichever isolate finished first. The
  resident server, its plugin sidecar, the pooled daemon, the
  answered-turn record, the library cache and the IDE route now serve
  only runs that build one context (or run no plugin at all), read for
  the package configs and `BUILD.gn` files below the targets; a pooled
  daemon or an IDE session over other roots than a run's answers it only
  when no plugin runs over either, and `--stats` names why a run went
  per run. The results no longer depend on which runs came before.
- `dartq analyze <folder inside a member package>` and
  `dartq analyze <file of a member package>` analyze the targets as
  `dart analyze` hands them to its server, by default (`--scope file`;
  was `--scope package`): the package's root skewed what the folder's
  context reads — a member whose own options do not include the
  workspace root's no longer drops the files the root's
  `analyzer: exclude:` names, which `dart analyze <folder>` reports.
  `--scope package` and `--scope workspace` remain for runs that share a
  wider server.
- A resident daemon whose ask could not take its job slot (the wait
  timed out, or the host stayed short of memory) no longer restarts its
  analysis server on the next ask, logging a missed diff as a bug: the
  edits that ask found are handed to the server with the next ask's.
  So are the files the server was started with whose bytes changed
  before the ask checked them: the check is made again, where the refused
  ask dropped it and the server kept answering the start-time bytes.
- The library cache's per-file facts table (`facts/*.bin`: each file's
  directives and API signature, kept by its stat) is read only by the
  dartq that wrote it: the file now starts with the cache format, the
  version and the binary, and a table another dartq wrote is built
  afresh, where an upgraded dartq trusted what the previous scanner and
  parser had read of an unchanged file.
- Every face prints its document to stdout in one write at its end, and
  `dartq daemon` and `dartq mcp` each frame in one write: past 8 KiB a
  document went out in pieces, between which another thread's output
  could land. No face holds the stdout lock while it computes —
  `dartq check`, `dartq packages` and `dartq mcp` did, so an output line
  from a thread the run waited for could hang it — and a face that fails
  with a panic prints none of its document.
- The in-process engine (`--engine`), `dartq daemon` and `dartq fix`
  run the analysis options' plugins under the run's own SDK — the one
  `--sdk-path`, `$DART_SDK`, `dartq.yaml`, `.fvmrc` or `PATH` resolved —
  instead of the `dart` on `PATH`: the official plugins' synthetic
  package resolves (`dart pub get`) and trains its snapshots with that
  SDK's `dart`, and every plugin starts under it. A run whose `PATH`
  held another SDK's `dart`, or none, failed the plugins' `pub get` or
  started them on the wrong VM. The synthetic package is kept per SDK,
  so runs under two SDKs no longer share one resolution and one trained
  snapshot.
- `dartq fix --role ignore_line` writes one `// ignore: a, b` above a line
  that reports several codes, where it stacked one comment per code and
  the analyzer read only the last, so the other codes still reported;
  into an existing `// ignore:` comment above the line the codes splice
  as one insertion. The codes list by their columns. Likewise
  `--role ignore_file` writes one `// ignore_for_file:` (or splices into
  the existing one) and `--role suppress` one `analyzer: errors:`
  section, where several codes wrote a repeated `analyzer:` key. The
  daemon's and MCP's `dartq/fix` answer the folded rows, and
  `dartq fix --dry-run` with `--role` prints the rows that apply writes
  (without `--role` it still lists every candidate).
- A line `dartq fix` inserts into a CRLF file ends in CRLF: the
  `// ignore:` and `// ignore_for_file:` comments, an
  `analysis_options.yaml` entry or section, and the line breaks of the
  code changes and of the built-in assists' edits take the break of the
  line they land on (the file's own on its last line), where they were
  always LF; re-spelling an existing `analyzer: errors:` entry in a CRLF
  options file keeps the line's CR, which it dropped. `dartq rename`
  inserts no line.
- A Dart file that is not UTF-8 (a UTF-16 one with its byte order mark,
  or one stray byte) is no source to the engine faces, as to
  `dart analyze`, which cannot read it: `analyze --engine` reports nothing
  in it and `uri_does_not_exist` for an import, export or part naming it,
  and `dartq fix` offers no row for it. The engine read such a file with
  each bad byte replaced, reported a row for nearly every character, and
  `dartq fix` offered rows that all came back stale on apply. UTF-8
  content an overlay sets for such a path is analyzed as given.
- A daemon-less answer from the library cache writes the answered-turn
  record, as an answer from the analysis server does: a tree the library
  cache already covered (one analyzed by an earlier dartq binary, or a
  state the tree returned to) was never recorded, so every run paid the
  library-cache probe again where the record answers in about half the
  time.
- The paths pubspec validation checks for existence — `flutter.assets`
  entries (with their resolution-variant folders), `path` dependencies and
  their `pubspec.yaml`, `screenshots`, `workspace` members — are analyzer
  inputs: one appearing or vanishing restarts the resident daemon's
  analysis server, misses the answer record and the library cache, and
  refuses the IDE session, where all of them kept the earlier
  `asset_does_not_exist`-family answer. A write into an existing asset or
  asset folder moves nothing, nor does a file added or removed beside a
  path that does not exist (an asset only a resolution variant holds, a
  missing path in the package root). A pubspec whose checked paths dartq cannot
  tell (it does not parse, or a number or boolean stands where a path is
  read) refuses the IDE session and is never cached.
- The IDE route: an options include reached through a symbolic link to a
  folder counts under the spelling the link resolves to, so its edit no
  longer goes unseen; such a session refuses from the start, and one whose
  target lies outside the workspace refuses as unwatched.
- Freshness sees what a symbolic link reaches changing where no event says
  so: a dangling link whose target appears, and the target of a link to a
  file edited, replaced or removed (outside the watched trees, or through
  an alias inside them). Every check re-probes them and walks when one
  moved — the resident daemon, the IDE route, and the daemon-less restore
  (the freshness archive format is now 2).
- Freshness sees a recorded file with other hard links written in place
  through a name outside the watched trees, which raises no event under
  them: every check re-stats such files and merges the ones that moved, so
  the resident daemon hands the server the change and the IDE route pins
  it, where both kept the earlier answer. A link made while the daemon
  runs counts too: on macOS its making raises an event for the file's
  folder, whose merge records the new link count, so only files with
  other links are re-stat'ed there; elsewhere no folder's watch sees it,
  and every recorded file is.
- The resident daemon restarts its analysis server for a change below a
  followed symbolic link to a folder, or when such a link appears, goes
  or is retargeted: the overlay it pushed under the target's spelling
  never reached the files the server analyzes under the link, so files
  added to or edited in a linked folder went unreported.
- Freshness walks a package root inside a dot folder of the workspace (a
  synthetic package such as `flutter_gen` under `.dart_tool`), whose files
  the analyzer reads as a dependency; their edits were seen only once the
  server's own watcher caught up.
- The sync cookie no longer creates a watched folder that vanished again
  (a deleted path dependency's folder), which turned `path_does_not_exist`
  into `path_pubspec_does_not_exist`.
- A resident daemon whose server starts with neither a restored tree nor a
  baseline walk waits for the walk first, so that server is held to its
  pinned inputs; they went unchecked for its whole life.
- The IDE proxy no longer stops forwarding (the IDE's analysis hangs) when
  the session refuses at its baseline because the walk's paths may differ
  from the server's: the refusal took a lock the check still held.
- The plugin sidecar admits a plugin's `diagnostics` only as a map of
  legal severities: Dart 3.13 validates that value, and blanking the
  `plugins:` section hid its warning.
- Freshness: a file appearing below a followed symbolic link whose target
  path holds a dot-named folder (pnpm's `node_modules/.pnpm`) is no longer
  missed between full walks.
- The daemon's `served.json` and the IDE session's shared first-analysis
  wait record are written by rename, so a reader never sees half a file;
  the wait record goes with its session's endpoint.
- `dartq fix` no longer overwrites an edit made to a file while it runs.
  Every row of a file's set is computed from the one text the engine
  analyzed (the lint and plugin rows read the file again, and a write in
  between paired one text's diagnostics with another's edits), and the
  apply writes only while the file still holds exactly that text: any
  change since, a deletion included, reports the file's rows `stale` and
  leaves it as it is, where an edit that left the anchors intact was
  applied over. A file opening with a byte order mark keeps it, and its
  rows count their offsets and columns from past it, as `dart analyze`'s
  diagnostics and `dartq rename`'s edits do, whether or not the engine
  reported on the file: they counted the mark where only the lint face
  read the file, so a fix patch's offsets there were one past the
  diagnostic's, and a line-1 ignore comment was inserted in front of the
  mark. The write itself compares the file again and replaces it by a
  rename, so a reader or a crash never sees half a file and the new
  content is never readable by more users than the old; on macOS a file's
  extended attributes (a Finder tag, a quarantine mark) are copied onto
  the new file byte for byte (a file with other hard links, another owner,
  a resource fork, an access control list, on macOS BSD flags such as
  `chflags hidden`, or on Linux extended attributes or an SELinux context
  other than the one its folder gives a new file, or one that cannot be
  read, is rewritten in place instead, keeping them, which a crash during
  that one write can leave half written, and so is one in a folder that
  takes no new file or one that may not be deleted); a file replaced by
  the rename is a new inode with a new creation time (macOS birthtime),
  so what tracks the file by inode or reads its creation time sees a new
  file; no temporary file is made
  in a folder with an access control list (macOS) or a default one
  (Linux), where a list denying the deletion of what the folder lets in
  kept the temporary file behind: the file there is rewritten in place, or
  created directly; a file it creates must still be absent, on a file
  system without hard links too (FAT, exFAT, many network shares, where
  `dartq init` failed), and a read-only file is refused; a name near the
  255-character limit is written like any other. On Windows a file with
  other hard links, one another program holds open without sharing its
  deletion, one with an access control entry of its own (not inherited
  from its folder, or a list that inherits nothing) or one with an
  alternate data stream (a download's `Zone.Identifier`) is rewritten in
  place too, keeping them. `dartq rename --write` refuses a file whose
  text differs from the analyzed one at all (it compared lengths and the
  renamed sites), renames in a file opening with a byte order mark, which
  it refused as changed, and writes the same way, and so do `dartq init`
  and the `dartq ide` edits of editor settings and `dartq.yaml`.
- On Dart 3.12 the plugin sidecar's host runs with its result cache
  again: a hook meant for the 3.13 plugin server had been added to the
  3.12 one's, whose anchor that server lacks, so every 3.12 host was
  built without its hooks. Such a host recorded no file a plugin read
  (an edit of one kept the old rows under a live host) and kept the
  rows of a part its library dropped, where `dart analyze` reports none.
  A 3.12 host whose hooks cannot all go in is no longer built: the run
  takes the analysis server's own plugins.
- The SDK behind the `dart` on `PATH` is found through a link to it
  (Homebrew's `bin/dart`, apt's `/usr/bin/dart`), where the engine faces'
  discovery looked beside the link and found none, and through a version
  manager's shim (mise, asdf), whose SDK the manager names (`mise which
  dart`, `asdf which dart`): nothing is run through the shim, installed or
  written. The answer is kept in dartq's cache (`shims/`, a folder only
  the user may open, in files only the user may read) until something
  mise or asdf read for it changes: their environment (`MISE_*`, `ASDF_*`,
  a tool's version among them) or `PATH`; in the folder, every folder
  above it and the home folder, the mise files (`mise.toml`,
  `.mise.toml`, `mise.local.toml`, `mise.<env>.toml`, `.mise/`, `mise/`,
  `.miserc.toml`, `.config/mise.toml`, `.config/mise/`, `.rtx.toml`), the
  `.tool-versions` (or the name `ASDF_TOOL_VERSIONS_FILENAME` gives it)
  and the version files a plugin may read for a tool with a `dart`
  (`*-version`, `.fvmrc`, `.fvm/`, and what an installed plugin declares);
  the global and system configs, which configs mise trusts, and the
  plugins and versions installed. A mise config with a template, or one
  that renames the config files, keeps no answer, nor does a plugin whose
  version files cannot be read off its declaration. Another manager's
  `dart` in a `shims` folder (proto's, scoop's, a pyenv-style script) is
  run once, as 0.1.38 did for every shim, with a one-line script that
  prints the VM's executable — now written as a new `0600` file in a
  `0700` folder of dartq's cache rather than the shared temporary folder,
  run with an empty package config so the directory's `pubspec.yaml`,
  packages and build hooks are never read, and removed after (`gc`
  removes one a killed run left behind). Its answer is kept until the
  shim, the variables named after the manager's home folder
  (`PROTO_*` for `~/.proto/shims`), `HOME`, `PATH`, that home folder's
  configs and installed versions, or a file named after the manager
  (`.prototools`) or a version file in the folder or above it changes;
  it may take 20 s. A kept answer holds
  the executable, the shim, the manager, the folder and a blake3 digest
  of the rest, never the environment's values (a `MISE_GITHUB_TOKEN`
  among them); an existing cache folder is narrowed to `0700`, and one
  another user owns, or one below a folder that another user owns or
  others may write without the sticky bit (a shared `XDG_CACHE_HOME`), is
  not used — mise and asdf are asked every time and another manager's
  shim is not run; the probe script's files take random names, so one a
  killed run left behind never fails the next probe. The answers an earlier build kept
  with the environment in clear are removed on first use. `dartq cache
  stats|gc` count the kept answers (the `shims` face) and remove those
  whose executable or folder is gone, that went a month unwritten or that
  are of the earlier format. A
  manager that gives no answer within 20 s (a run waiting on it says so
  after 2 s), or answers and does not exit by then, is killed and given
  up on; `dartq analyze`'s official face waits 2 s at most, since without
  the answer it runs `dart analyze` through the shim per run. The silence
  is kept in the same cache for 10 min, or until the stamp moves, and a
  wait no longer than the one that went unanswered does not ask the
  manager again. No other SDK stands in for the unknown one: the
  engine faces stop with the reason and how to name the SDK (`DART_SDK`
  or `--sdk`) rather than take the fvm default, which may not be the SDK
  the shim runs `dart analyze` on, and `dart analyze` runs through the
  shim on the SDK the shim picks, the stderr line saying how to name one
  (`DARTQ_DART`). A pre-release SDK's `--stats` line says the IDE
  route refuses it (it ran per run without a word).
- On Dart 3.14 and later the json face prints every context message's
  offsets as 0, as `dart analyze` does there: its dartdev reads the
  diagnostics over LSP and looks the offsets up in a file named by a
  `file:` URI, which it cannot open, so they come out 0. dartq printed
  the analysis server's real offsets, the only bytes in which its answer
  differed. `scripts/ide-parity.sh` now fails such a difference (it was
  an informational note when the integration-off answer differed the
  same way) and names it as the resident path's.
- Freshness sees a chmod or chown, which moves only a file's ctime: who
  may read a recorded file (its permission bits, owner and group) is part
  of its stamp, so the resident daemon re-reads a Dart file and restarts
  for an input such as `pubspec.yaml`, the IDE route pins or refuses, and
  an answered-turn record misses — each kept the earlier answer. A path
  pubspec validation checks whose stat fails for another reason than its
  absence (a folder on the way closed by a chmod) reads apart from an
  absent one, since the validator throws there and the pubspec loses
  every diagnostic; an absent asset's variant folders are told by their
  directory entries, as the validator lists them. Nothing is stat'ed
  more than before.
- A folder created empty (or holding other names) beside a missing
  `flutter.assets` file no longer restarts the resident daemon's
  analysis server or refuses the IDE session: only a folder holding a
  file of the asset's name can change what the validator finds.
- `dartq fix` offers the `// ignore:` and `// ignore_for_file:` comments
  for every file. The offers were deduplicated across the whole run, by
  line and code for the line comment and by code for the file comment, so
  a file reporting a code on a line another file had already reported it
  on got no line comment, and every file after the first reporting a code
  got no file comment — in the proposals, the `--role ignore_line` and
  `--role ignore_file` applies, and the daemon and MCP fix faces alike.
  A line reporting the same code more than once still gets one comment.
- The in-process engine (`--engine`) reads a class's earlier `with` entry
  declared in another library, applied with type arguments
  (`class C extends B with Holder<int>, Needs`), as the class writes it.
  It read the arguments through the declaring library's types, so the
  check whether that entry implements a later mixin's `on` constraint
  answered for another type: `mixin_application_not_implemented_interface`
  went missing or was reported wrongly, or the run panicked (exit 4).
- The in-process engine (`--engine`) counts a call inside a closure as an
  operand of a constructor call the closure itself makes. It dropped the
  call, so a conditional in that constructor call's arguments
  (`() => Box(child: pick(x) ? make(x) : x)`) folded the wrong operands:
  `non_const_call_to_literal_constructor` was reported for a creation
  whose arguments are not constant, or the run panicked (exit 4).
- The in-process engine (`--engine`) reads a property access left
  unfinished above an `await` or a name as `dart analyze` does. `x.` above
  `await y.foo();` (and `x.foo` above `await y.bar();` or `bar();`) parses
  as a declaration of a variable whose `;` is missing, which the analyzer
  turns back into the statements meant: the access, then the `await`
  expression or the rest of the line. The engine kept the declaration, so
  it reported `undefined_identifier_await`, `undefined_class` and
  `unused_local_variable` where `dart analyze` reports `x` and `y`
  undefined.
- The engine's `empty_statements` no longer reports the `;` of a for
  loop's absent condition (`for (;;)`, in a statement or a collection
  element): `dart analyze` holds no statement there.
- `dartq fix` removes an unused label and the `!` of a null check that
  always fails again: both rewrites expected spans the analyzer does not
  report (the label's name without its colon, the `!` without its
  operand), so neither fix was offered.
- The engine's exhaustiveness witness for a record lists its named fields
  by name, as `dart analyze` does (`(a: E.b, b: false)`); it listed them
  in the order their names were first seen in the run, so the same file
  could read either way depending on what was analyzed before it.
- The library cache no longer answers for a pubspec path whose stat fails
  for another reason than its absence (a folder on the way closed by a
  chmod) with the rows of the tree where the path is absent, or the other
  way round: its key took both for one, while the pubspec validators
  throw on the first (the pubspec loses every diagnostic) and report
  `asset_does_not_exist` and its family on the second. The same holds for
  an options include outside the walk and the SDK's release files. Entries
  of the earlier format are a miss.
- `dartq fix` resolves a relative file
  against the working directory: a bare file name (`dartq fix a.dart` in
  its folder) found no workspace, so the semantic pass did not run, and a
  path spelled `./a.dart` or from below the package root missed the
  analysis options file above it, so its lints did not fire. Every
  spelling of a file now answers the same sets, in the caller's spelling;
  an options file a relative target found is spelled relative to the
  working directory.
- `dartq impact`, `dartq compat`, `dartq rename` and `dartq debug launch`
  resolve a relative file against the working directory, or, when it
  names no file there, against their package (or worktree) directory:
  `impact` resolved it against the directory argument only, so
  `dartq impact a.dart ..` from `lib/` was refused, and `compat` and
  `rename` against the working directory only. A relative file that
  names one file from the working directory and another from the
  directory argument is refused at the usage tier (exit 64), the message
  naming both, instead of taking the working directory's — for
  `dartq impact` that changed which file 0.1.38 answered for.
  `dartq fix` takes no directory argument: its files resolve against the
  working directory alone.
- An answered-turn record or library cache entry no longer answers for a
  plugin host whose plugin code reads what the host cannot record (the
  clock, the environment, processes, the network, randomness): with no
  daemon up and on a resident daemon's cold start, both replayed that
  host's rows, which need not be what `dart analyze` reports now. Such a
  host's runs go to the analysis server and write neither; the events log
  says so. One check decides this and the early answer alike.
- The plugin host no longer takes a file its plugin code reads behind a
  closed folder, behind a file, or through a link loop for an absent one:
  its input fingerprint spelled every failed stat as absence, so a
  plugin that reads `File.existsSync()` false either way but gets
  another error from the read kept its live host and its answer records
  across the switch. Absence and any other failure now fingerprint apart,
  on the host's side and dartq's alike; an inputs file of the earlier
  format pins nothing.
- The in-process engine (`--engine`) parses a class member like
  `var get b, c;` as `dart analyze` does: a getter `b`, an
  `expected_class_member` at the `,` and a field `c`, where it recovered
  an operator member named `,` and reported `invalid_operator`,
  `missing_keyword_operator` and `missing_method_parameters` instead.
- When an export directive brings in several names another export
  already brought in from elsewhere, the in-process engine
  (`--engine`) and `dartq daemon` name the same one in its
  `ambiguous_export` as `dart analyze` does: the first the exported
  library declares, or the first a `show` clause lists. The name used to
  follow the order dartq first read the names in, so two runs over the
  same files could report different names. Reordering top-level
  declarations now counts as an API change of the file, so a resident
  daemon recomputes the libraries that export it.
- A library's re-exported names follow its export directives, as in
  `dart analyze`: when two exported libraries declare the same name, the
  first directive's wins for importers, and an `ambiguous_export` against
  the library names the first re-exported name in directive order. Both
  used to follow the order dartq registered the exported libraries in.
- `dartq daemon` no longer panics in its background warm-up when a
  `pubspec.yaml`, package config or analysis options change rebuilds the
  analysis universe while warm-up work is queued: the queued step ran
  against the closed context, logged a panic and dropped the warm-up
  until the next settle. It now continues on the rebuilt context.
- A resident daemon on a busy host writes its library cache entries and
  reports an early answer its settle contradicts again. Both wait for the
  file watcher to prove the tree held still since the analysis, and that
  wait was the one a run's answer allows: 10 ms on a small tree, less than
  the watcher takes to deliver on a loaded host, so the entries went
  unwritten (`library cache not saved (the sync barrier did not hold)`)
  and a contradicted early answer was logged as inconclusive and kept its
  entries until the next write. The proof is taken after the reply, and
  now waits up to 1 s.
- The job gate no longer reads a lock it let go as still held. A lock
  released by closing its file stays held while another thread of the
  process spawns a child, until that child starts its program (the spawn
  copies every descriptor, close-on-exec ones too), so a peer could take
  an idle resident analyzer for busy and not release it to make room, or
  wait on the gate for a few milliseconds more. The gate unlocks its
  locks, and the probe locks it takes on other holders' files, before it
  closes them.
- Every other file lock dartq takes is now unlocked before its file closes
  too, so none reads as held after its owner let go while another thread
  spawns a child: the analyzer daemon's busy and start locks, the session
  daemon's busy and election locks, the library-pack, budget-pass,
  plugin-host build and use, IDE rows and `dartq ide enable` locks, the
  build cache's pin and tree locks, the content store's books lock and the
  run queue's tickets. A daemon could be read as busy and kept, a cache
  pass skipped, or `dartq ide enable` refused with "another `dartq ide
  enable` is running" when none was.
- `dartq test` no longer hands the pipe its interrupt handler wakes on to
  every test runner it spawns after the first, nor to their children: the
  pipe was opened without close-on-exec.

## [0.1.38] - 2026-12-22

### Fixed

- The Windows build: the IDE route's endpoint liveness check is unix-only
  like the rest of the route. 0.1.37 was tagged but never released; its
  changes ship here.

## [0.1.37] - 2026-12-22

### Added

- `dartq ide enable | disable | status`: `dartq analyze` can answer from the
  analysis server a running VS Code-family or JetBrains IDE already has over
  the workspace, when it can show the answer equals `dart analyze`'s (off
  until `dartq ide enable`; `DARTQ_IDE=0|1|shadow` overrides). `enable`
  edits one key in each VS Code-family `settings.json` that has the Dart
  extension and adds one line to each JetBrains product's vmoptions file,
  backing every file up; `disable` restores them byte for byte. `enable
  --project` wires a repository instead, ready to commit: its own trampoline
  and its `.vscode/settings.json` pointing at it by a relative path. The
  IDE's server starts through a trampoline that `execv`s into the proxy (or
  the stock server when no dartq passes its probe), so no extra Dart VM
  stays resident.
- With the IDE route on, `dartq analyze` asks the IDE right after the
  daemon-less probe and ahead of a live resident daemon, which then idles
  out instead of holding a second copy of the analysis; a run that finds
  the IDE still in its first analysis waits for it (up to 150 s, not under
  `--no-queue`) instead of analyzing the workspace a second time beside
  it. Aims the IDE's folder-wide analysis leaves out (`analyzer.exclude`,
  dot-named folders) take the usual route. Known limit: once a Dart file
  appears or vanishes, the IDE session answers no more until the IDE
  restarts its analysis server — the server picks such changes up through
  its own watcher, with no barrier to wait on.

### Changed

- The plugin sidecar and the IDE proxy (both protocols, plugin offload
  included) now serve Dart 3.13 with `analysis_server_plugin` 0.3.26 and
  0.3.27. Its
  driver-based plugin server answers requests before it analyzes, so the
  sidecar host waits on a completion barrier of its own (`dartq.settle`)
  that also re-runs a library's plugin rules when an imported library's
  API moved — which the plugin server itself skips. The IDE proxy also
  answers on Dart 3.11 (plugin-free workspaces; no offload there), whose
  server holds every fact the route rests on (`tools/ide-upstream`).
- The sidecar's per-library plugin result cache is back on Dart 3.13
  (`analysis_server_plugin` 0.3.26 and 0.3.27). A new host — a new IDE
  session, a daemon's first start, a second worktree — pushes a stored
  library's plugin diagnostics when the driver reports its errors,
  without resolving the library or running a rule, when the library's
  files, options and plugin configuration, and the process's recorded
  inputs are as stored and the analyzer's own requirement check holds for
  both the resolution and the rules (another worktree's results: when
  every file the library reaches has the same content). On a generated
  2,000-library workspace the first round drops from 10.1 s and 283 MiB
  (byte store warm, cache off) to 1.6 s and 157 MiB. The host key no
  longer depends on where a path plugin lives, so worktrees share the
  host build, its byte store and the cache. `--stats` and `dartq ide
  status` show the cache's verdict and its served and analyzed counts.

## [0.1.36] - 2026-12-14

### Fixed

- `dartq analyze --no-queue` now skips the job gate when a resident
  analyzer daemon serves the run. The flag only bypassed the gate inside
  the client process, so the daemon still queued its server start (and an
  idle server's slot) behind another job and told the user to rerun with
  `--no-queue`. The ask now carries the flag: for that ask the daemon
  books the server's memory without waiting and takes no slot, and the
  next ask without the flag queues as before. A `--no-queue` run that
  finds the daemon waiting at the gate for another ask runs its own
  one-shot analysis server instead of queuing behind it.
- Two crash-tier passes on different threads that finished out of order
  left the internal-error panic hook installed after both returned, so any
  later panic in the process exited with code 4. The hook is now shared
  by every armed pass and removed when the last one returns.
- The in-process engine (`--engine`) no longer reports
  `argument_type_not_assignable` for a generic creation passed straight to
  a parameter whose type fixes its type arguments: `f(const
  Expression(null))` against `f(Expression<bool> e)` now infers
  `Expression<bool>` from the parameter instead of the to-bounds
  `Expression<Object>`.
- The in-process engine no longer splits a named argument with a compound
  value (`super(x: c ? 1 : 2)`) into extra positional arguments, which
  reported a phantom `extra_positional_arguments` against an empty
  parameter list.
- The in-process engine now checks the arguments of an implicit `call`
  through a getter or field (`ctx.expression(ctx)` over a getter whose
  type declares `call`) against `call`'s parameters; the mismatch was
  missed.
- The in-process engine no longer reports `dead_code` for a `case null:`
  that follows `case final v?:` in a switch over a nullable member read
  (`switch (b.next)`).

## [0.1.35] - 2026-12-07

### Changed

- `test` through every forwarding face now runs the `dartq test` engine
  (result replay, grouped runs, the job gate): `dartq flutter test`,
  `dartq fvm flutter test` and the `flutter` PATH shim run as `dartq test
  --flutter`, `dartq fvm dart test` and the `dart` PATH shim as `dartq
  test`. Arguments pass verbatim; output, reporters and exit codes are the
  stock runner's. The engine runs the flutter/dart the face resolves, so
  `dartq fvm …` stays on the fvm chain and the `build_cache.flutter` pin
  and `DARTQ_FLUTTER`/`DARTQ_DART` keep their precedence. Lines the engine
  cannot reproduce (devices, `integration_test` suites, coverage, non-VM
  platforms, `--help`, unknown options) take the face's previous route —
  the build cache for the flutter faces — after one `dartq: delegating to
  … — <reason>` line on stderr.

### Fixed

- `analyzer.official.library_cache`, `answer_records` and
  `plugin_sidecar` in `dartq.yaml` no longer make the CLI reject the whole
  file (`dartq.yaml unreadable (... unknown field ...)`, every other
  setting ignored). The strict `analyzer.official` schema now declares the
  keys the analyzer host reads directly, and the host's key names live in
  one place that a schema test pins. Misspelled keys still fail loudly.

## [0.1.34] - 2026-12-07

### Changed

- The Flutter build cache's default store budget
  (`build_cache.budget_gb`) drops from 96 GiB to 16 GiB. On a large
  Flutter monorepo of about 23k Dart files, one cache entry (the output
  blob of one `flutter assemble` run) weighs roughly 100–250 MB. Entry
  keys exclude Dart source, so the count follows the target × build mode ×
  platform × define combinations: about 24 combinations at up to 300 MB
  is about 7 GB. The 16 GiB default leaves room for old and new entries
  to coexist across a Flutter SDK upgrade. A `budget_gb` set in
  `dartq.yaml` (project or global) still takes precedence over the
  default. Stores already above 16 GiB are trimmed on the first ingest
  that finds them over budget.

## [0.1.33] - 2026-12-07

### Added

- The per-library result cache of the official analyze path, on by
  default (off: `DARTQ_LIBRARY_CACHE=0`, or
  `analyzer.official.library_cache: false` in `dartq.yaml`). It was off
  by default until the daemon-less starts below — the event-history
  restore, the live daemon's writes and the client-side probe — passed
  the differential fuzz with zero divergences: 1,250 synthetic steps
  with half the asks daemon-less, 34 steps over one package of a
  22k-library Flutter workspace and 12 over the whole workspace. A
  daemon that starts with no live server — the last one exited or was
  released — keys every library of the walked
  tree and, when every key hits, renders the stored diagnostics through
  the server's own render with no Dart process started; any miss runs
  the server as before. A library's key is its units' full content, the
  conservative API signatures of everything it reaches through
  imports, exports and parts (computed with dartq's own scanner and
  parser: only top-level function and class, mixin, enum and extension
  member bodies without `super` are left out), every analyzer input the
  walk records (options and their include chains, pubspecs and the paths
  their strings name, package configs), the SDK and the plugin mode.
  Entries are written only from a settled server's error map, after a
  second walk and load proved the tree held still through the analysis;
  they live in one pack per served shape, relative to the repository
  root so worktrees share them, and count in `dartq cache stats|gc`
  (the `library` face) and the analyzer caches' disk budget. A file
  dartq cannot parse makes the tree uncacheable.
- `scripts/fuzz-parity.sh --cold P`: a step's ask finds no resident with
  probability P (the library cache on, answer records off), and
  `checkout` steps return the tree to an earlier cold step's state. The
  summary also tallies how each daemon-less start got its tree
  (`tree replayed`, `tree walked (why)`).
- The library cache's daemon-less starts no longer walk the tree on
  macOS: the freshness snapshot is archived with the file-system event
  id read before it was taken and a canary written into every streamed
  directory, and the next start replays the event history since that id
  (`FSEventStreamCreate` from it), re-stat'ing only the paths it names
  through the live watcher's own merge. The history is trusted only when
  every stream's canary shows up in it (a purged or truncated database
  or a volume that logs nothing loses it), the volume's event-database
  UUID, the streamed directories' device and inode and the dartq binary
  are the archived ones, the file system is local, no
  `MustScanSubDirs`/`UserDropped`/`KernelDropped`/`EventIdsWrapped`/
  `RootChanged`/`Mount`/`Unmount` event arrives, and the replay finishes
  within 2 s; files with several links and out-of-tree config files are
  re-stat'ed every time, and a package config naming roots the merge
  does not cover, a retargeted symlinked directory or an entry on
  another device fall back to the full walk, which marks its own result
  for the next start. The archives live beside the library cache's packs
  and count in its stats, gc and byte cap. `DARTQ_TREE_HISTORY=0` always
  walks; Linux walks.
- A live daemon writes the library cache's entries after every settle
  it answered (after the reply, beside it on the worker), keyed by a load
  of the tree its freshness check answered and held to a second load
  once a sync barrier proved nothing moved; it archives the tree under
  that barrier too, and does both again before it idles out or exits.
- With no daemon up, `dartq analyze` runs the cold probe itself: an
  answered-turn record or a full library-cache hit answers without
  starting a daemon (any miss starts it as before). `DARTQ_CLIENT_PROBE=0`
  always asks the daemon.

- Orphan defense: every dartq process that starts children it must not
  outlive keeps a record under `<ledger>/procs/` (pid + start time, so a
  reused pid is never signaled) and a guard — `dartq __guard`, in its
  own process group, holding a pipe only the owner writes. The owner's
  death closes the pipe however it died, `kill -9` included, and the
  guard also watches the owner itself (kqueue `NOTE_EXIT` on macOS,
  `PR_SET_PDEATHSIG` plus the parent pid on Linux); it then takes down
  every watched child with its tree — SIGTERM, one second, SIGKILL,
  each pid re-checked against its start time right before each signal;
  Gradle and Kotlin compile daemons are spared. A process group is
  signaled whole only when dartq made it (a resident started as a group
  leader by its dartq client, or a watched child leading its own) and
  every member is a target; a member outside the watched trees — the
  `tee` of a shell job `dartq … | tee` — is never signaled. A guard
  killed before its owner is started again a second later. Watched: the
  analysis server and plugin host (the server ignores stdin EOF, so the
  guard is what stops it), `dart test` / `flutter test`
  runners, `frontend_server` and kernel compilers, the `flutter` child of
  `dartq flutter` and the shims, debug apps, engine plugins, per-run
  `dart analyze`. A record whose owner and guard are both dead is reaped
  by the next dartq command's startup sweep.
- `dartq doctor processes`: one JSON line per dartq-related process —
  worktree, role, RSS, idle time of its resident, orphan state;
  `--kill-orphans` reaps the orphans first.
- `scripts/fuzz-parity.sh`: differential parity under random edits. Each
  step edits a corpus (function bodies, public API, syntax errors, files
  added/deleted/renamed, parts, imports, `analysis_options.yaml`,
  pubspecs with or without `pub get`, plugin rule sources and the files
  a plugin reads, mixed rounds, reverts, resident kills), runs dartq at
  once and then the oracle on the same tree with the same SDK, and
  compares `dartq analyze --format json` with `dart analyze
  --format=json` as (severity, code, file, line, column, message) sets,
  or `dartq test` with `dart test` / `flutter test` as (outcome, suite,
  name) sets, exit codes included. Oracle answers are cached by the
  tree's content hash. A divergence is shrunk to a short scenario file
  that `--scenario` replays. Corpora: `tests/fuzz/workspace` (a pub
  workspace with three members inheriting the root options, a path
  plugin and a file the plugin reads), `tests/testface/*`, or any
  workspace given with `--corpus` (`--in-place` restores every touched
  file). CI runs fixed seeds and the saved reproductions under
  `tests/fuzz/regressions/` (the `fuzz-parity` job).

### Changed

- The freshness walk stats only the files it records and `realpath`s
  only symlinked directories (`d_type` tells the rest apart), and the
  plugin sidecar's search for nested options files walks in parallel the
  same way: on a 60k-file workspace the walk took 0.3 s instead of 3 s,
  the options search 0.5 s instead of 1.8 s.
- The library cache reads its tree faster: a load of an unchanged tree
  is kept per served shape and reused while every file's identity, the
  environment key (recomputed) and every missing import target hold;
  the per-file facts table is binary; the snapshot's own stats prove a
  file's identity instead of a second stat per file. Entries stay for 32
  writes without a reference (was 8), at most four trees' worth per pack.
  A daemon-less hit over a 22k-library workspace took 0.2 s.

- Job gate: the available figure on macOS is free (speculative pages
  included) + purgeable + the file-backed inactive pages
  (`host_statistics64`, its host port taken once per process), the
  memory a new job gets without compressing or swapping anyone —
  `kern.memorystatus_level` counted active anonymous pages too (36 %
  free on a 24 GB Mac whose clean pages were 3–4 GB). Admission also
  reads the pressure level (`kern.memorystatus_vm_pressure_level`,
  raised to warn by a swap-out rate past 32 MiB/s measured over a window
  every dartq process shares, so a one-shot CLI sees it too; on Linux
  PSI `full avg10` ≥ 10 critical, ≥ 2 warn (or `some` ≥ 50), read from
  the process's cgroup v2 `memory.pressure` when it has one, whose
  `memory.max` also caps the physical and available figures): at warn a
  heavy job starts only while no other runs, at critical none starts. A
  job short of memory with no other job running runs alone at its least
  as long as the clean memory holds that least; short even of it, it
  waits. A wait only the host can end — critical pressure, or that
  clean-memory wait — repeats its note every 15 s (what it waits for,
  the largest programs to quit, `--no-queue`) and gives up after 5
  minutes (`DARTQ_HOST_WAIT_SECS`) with exit code 75 for `analyze`,
  `test`, the engine faces and `dartq flutter`. `memory.max_percent`
  stays the budget's cap and `memory.max_concurrent` an optional one.
  `DARTQ_MEMORY_PRESSURE` injects the level.
- Residents under pressure, graded: warn — the steady state of a busy
  Mac — releases no resident; it sheds the warm standby (two samples)
  and shortens the idle timeout to 2 minutes, as does available memory
  under twice the reserve (4.8 GB on a 24 GB Mac). Available memory
  under the reserve for 30 s, or critical pressure (or available under
  the critical floor) on its first sample, releases every idle resident
  — analysis servers with their plugin hosts and standbys, session
  daemons, the sampling resident itself last. Each tick takes one host
  sample. The growth brake also fires at critical pressure.

- The job gate's `memory.max_concurrent` counts jobs running, not
  residents alive. A resident analyzer (with its plugin host) or session
  daemon holds a job slot only while it computes — its first analysis,
  an incremental settle, a plugin host rebuild, a standby adoption, a
  pooled root change, a served client — and gives it up when it turns
  idle, keeping its memory lease. Turning busy again it takes a slot in
  the same first-come line as every other job. Answers that compute
  nothing (an unchanged tree, an answered-turn record) take no slot.
  Under `max_concurrent: 1`, two worktrees analyzed in turn no longer
  release each other's idle resident (every switch was a cold start);
  memory shortfall and pressure still release idle residents as before.
  A resident of an older dartq that holds its slot while idle is still
  counted and released for the count.

### Fixed

- analyze (official, resident): an `analysis_options.yaml` or
  `pubspec.yaml` ERROR — a YAML parse error — again makes the exit code
  3. dartdev leaves these rows out of its machine and json faces but
  counts them; the resident face rendered without them and exited 0
  (or 2), where `dart analyze` exits 3.
- analyze (official, resident): a server that runs analyzer plugins
  itself (the sidecar off, refused or failed) restarts when any file
  under its roots changed — the dot and `build` directories aside — not
  only a Dart source or an analyzer input. Its plugins keep what they
  read in statics: an edited file a rule reads (a name list, a rule
  config) kept the old diagnostics where `dart analyze` reads the file
  again. Such a start writes and serves no answered-turn record either.
- analyze (plugin sidecar): a part that its library drops loses the
  plugin diagnostics the library's last analysis gave it. Upstream's
  `PluginServer` sends nothing for a part no library includes, so the
  old rows stayed; `dart analyze` reports none for it.
- analyze (official, resident): an in-place edit outside the walked
  tree — a hosted or git package in the pub cache, a package of the SDK
  installation, the SDK's own libraries — no longer leaves daemon-less
  starts answering the old diagnostics from the library cache or an
  answered-turn record. The analyzer reads these files by content, and
  no package config change announces such an edit. Every daemon-less
  start now stats each Dart and analyzer-input file under the
  `package:` directory of every package the package configs name
  outside the walk, and under the SDK's `lib/`: 13.6k files, about
  40 ms more per daemon-less start on a 22k-library Flutter workspace
  (0.17 s to 0.20-0.23 s with the event history). The library keys fold
  the content of those files, read again only when a file's stat
  changed, and the record's stamp set holds their stats. A live daemon
  re-stats them beside every freshness check and restarts its server
  when they moved. An import that reaches the pub cache or the SDK
  installation outside those directories makes the tree uncacheable.
- analyze (library cache): an edit made and undone while the server
  analyzed — the bytes, the size and the mtime put back — no longer lets
  the entries of that analysis be written when the event history is
  off. The second load is now held to every file's ctime too, as the
  event-history replay already was, and the out-of-tree config checks
  compare ctimes as well.
- analyze (library cache): a row naming a path that holds the
  repository root's spelling inside a longer path (a root spelled as a
  suffix of another directory's path) no longer makes the entries unsaveable or
  respells that path under another worktree. The root is replaced only
  where a path starts, and the entries are refused only when a row names
  the root itself.
- analyze (library cache): concurrent saves of one pack (two daemons,
  worktrees of one repository) no longer drop each other's entries. The
  read, merge and write run under a lock on the packs directory.

## [0.1.32] - 2026-12-05

### Changed

- analyze (plugin sidecar): a pub workspace whose member packages'
  options files include the root options file — inheriting its
  `plugins:` — is admitted. The analyzer composes a context's plugins
  from the root options file alone (`AnalysisDriver.pluginsOptions`)
  and `PluginServer` runs each library under its own file's
  `pluginConfigurations`, an include merging the root's section in;
  the host reads the files as they are on disk and so inherits exactly
  what `dart analyze` does, while the main server reads the root
  through its overlay. The member's own options diagnostics do not
  move: `plugins_in_inner_options` only reads a primary source's own
  map, and the included root validates as a non-primary source. The
  inheritance is admitted only inside one workspace: the root options
  file's directory holds the workspace root pubspec (a `workspace:`
  list of plain paths, no `resolution:` of its own), and every pubspec
  between the nested file and the root is a member that list names,
  declaring `resolution: workspace`. Any other nested file that
  includes the root refuses, and so does an options candidate that
  exists as no file. On
  a large Flutter monorepo (22,859 files, four members whose options include the root's)
  the sidecar used to refuse this shape; a whole-workspace cold
  `dartq analyze` now reports the same 116 diagnostics as `dart analyze`.
- analyze (official): the start overlays go in after
  `analysis.setAnalysisRoots` answers, read while the server builds
  its contexts. The overlay file system scans every overlay for each
  folder listing and folder existence check, so 25,000 overlays
  standing while the contexts were built cost 130 s of
  `setAnalysisRoots` on a large Flutter monorepo (186 s, against 44 s); pushed past it,
  they cost 13–20 s. A whole-workspace cold start over warm caches
  takes 111 s instead of 238 s.
- analyze (plugin sidecar): the nested options walk keeps its visited
  directories in a hash set (28 s to 2 s over a large monorepo's 20,000
  directories).

### Fixed

- analyze (official): a server that runs analyzer plugins itself — the
  sidecar off, refused or failed — gets no start overlays and the
  one-shot direct drive none at all. Bulk overlays ended its first
  analysis's busy status while the plugins were still analyzing: on
  a large Flutter monorepo, the server reported idle at 118 s with 7 of the 116 plugin
  diagnostics, where `dart analyze` stays busy to 465 s. Such a server
  takes no change in place either: every Dart edit, addition or
  deletion restarts it, and so does a pooled roots change. Its status
  is the server's own analysis or the plugin isolate's single reported
  flag, and `PluginServer` runs requests concurrently, each
  `analysis.updateContent` or `analysis.handleWatchEvents` setting the
  flag on entry and clearing it on exit; an edit's overlay overlaps the
  watch event of the same edit, so the first of the two to finish turns
  the status idle while the other is still analyzing. On a large Flutter monorepo an edit
  in this mode costs a fresh server's first analysis (about 4 minutes
  over warm caches) instead of 15 s; the sidecar mode is unaffected.
- analyze (official): the start overlay reader thread panicking is a
  server fault for this ask (one restart, then the per-run fallback),
  not a daemon crash.
- analyze (plugin sidecar): the host's first analysis may take up to
  an hour, the main server's own bound, instead of 10 minutes. A host
  without a byte store or result cache yet (a new plugin source key or
  resolution) needs over 10 minutes on a large Flutter monorepo beside the main server's
  first analysis, and the timeout added the main server's plugin run
  on top. The cost: a host that hangs without exiting holds the ask up
  to an hour before the main server restarts with its own plugins (a
  host that exits or errors fails at once). The wait is this daemon's
  alone: other worktrees' daemons only meet it at the machine-wide
  memory gate, where this daemon's slot stays held as for any analysis
  in flight, and the host's build lock is not held while it analyzes.

## [0.1.31] - 2026-12-04

### Added

- flutter (build cache): `flutter run`'s kernel cache replays. A session
  that ingests its hash dirs takes along the seed dill flutter copies
  into the build dir after the session's first compile
  (`<buildDir>/<md5>.cache.dill.track.dill`), and a later hit places it
  fill-only-missing — URI-rewritten across trees, like a payload dill —
  so in a fresh checkout or a wiped build dir the resident compiler
  initializes from it instead of compiling the app from scratch;
  `frontend_server` recompiles every library whose source differs from
  the seed. On a large Flutter monorepo (Flutter 3.44.9, a 449 MB track dill) the resident
  compile takes 7.5 s instead of 56.9 s, and `flutter run -d
  flutter-tester` in a wiped tree is ready in 121.9 s instead of 222.5 s
  (the tester bundle's own kernel compile, forced on every run, is the
  rest). The seed never ingests on its own: a session ended by a signal,
  or one whose platform build touched no hash dir, stores nothing.
- analyze (plugin sidecar): a per-library plugin result cache in the
  host's byte store. A library's plugin diagnostics are reused when its
  key (the library's and its parts' content, the options signature and
  plugin configurations, its package and pubspec, the SDK, the input
  generation) matches and two requirement manifests still hold against
  the element model: the driver's own for the library's resolution and
  one recorded while the rules ran — the analyzer's fine-grained check
  for reusing its own diagnostics. Files and directories plugin code
  touches through `dart:io` (recorded with `IOOverrides` while plugins
  register, start and run rules) are process-wide inputs in
  `plugin-inputs.json`: any change starts a new generation, a live host
  whose inputs moved restarts, and an answered-turn record is pinned to
  them. Plugin code naming `Platform.environment`, `Process`, a socket,
  `DateTime.now` or `Random` builds a host without the cache. On a large Flutter monorepo's
  largest package (2545 libraries) a function-body edit takes 0.34 s (1.28 s
  before) and a public API change of a library 1039 others import 1.30 s
  (8.85 s); a dead daemon's successor with one file edited is bound by
  the main server, 16.4 s (28.5 s). Filling an empty cache costs the
  first analysis 34.6 s (28.5 s). `--stats` counts the libraries served
  and analyzed.
- test (flutter): runtime-proven cache guards. A drifting, HTTP or
  wall-clock read reachable through the import closure no longer refuses
  the suite: every call site of one (`SecureSocket.startConnect`,
  `Process.run`, `HttpClient()`, `DateTime.now`, `Isolate.spawnUri`, and
  the sites inside a hosted `dio`/`http`/`grpc`/`clock`… package an import
  trigger names) becomes a guard, and a suite's green outcome is cached
  only when its grouped tester — run with its VM service on — reports the
  innermost function enclosing every guard uncompiled after the suite (the
  JIT compiles before it calls; code no function encloses counts as run).
  Unlike the stock tool's testers (`--disable-vm-service`), such a tester
  runs a VM service on an ephemeral port; its one `The Dart VM service is
  listening on …` line is consumed before any suite starts, and a suite's
  events and output are unchanged unless it asks `dart:developer` for the
  service. A tester that compiled a guarded function retires, so every
  suite is judged on code only it could have compiled. A stock run never
  caches a guarded suite; `dart:ffi` still refuses. Launch reads
  (`Platform.script`, `Platform.executableArguments`) are guarded the same
  way instead of sending the suite to the stock tool: one that ran reruns
  the suite stock.
- test (flutter): a red suite's stock outcome (each test's name and
  result, and each error event's test, failure flag and message — what the
  suite's share of the exit code follows from) is recorded under its key,
  and a later grouped run of the same inputs reporting the very same
  outcome is final instead of rerunning under the stock tool. Failures are
  still never replayed.
- test (flutter): location reads (`Directory.current`, `Platform.script`,
  `Uri.base`, `Process.*`…) are guarded too. A suite reaching one keys on
  its own closure and literals, and a run proving none of them ran stores
  under that narrow key; a run that may have read one stores under the
  whole-package key as before. A stock red outcome confirms under the
  narrow key only when a grouped run of the same invocation, proven narrow,
  reported that very outcome.
- test (flutter): touches of state a tester's engines share (`FontLoader`,
  `loadFontFromList`, `IsolateNameServer`, `Directory.current =`) and
  native code (no function compiled in any library that declares or can
  call a `dart:ffi` native, by import or re-export) no longer give a suite
  a tester of its own: a tester that ran one retires after the suite, which
  itself ran on state no earlier suite had touched.
- test (flutter): a stale resolution runs the tool's `pub get` (printed as
  the tool prints it) instead of handing the whole run to the tool, and a
  `pub get` whose inputs are byte for byte the ones the previous one left
  is skipped.

### Changed

- test (flutter): the grouped pass compiles every hostable suite of the
  package whichever subset it runs, so a run of unchanged code adopts
  the previous kernels (and runs even a single suite grouped); kernels
  key on the result cache's code digests instead of a second closure
  read; placement reads the cache's stamps and walks each suite's
  `flutter_test_config.dart` closure too; the compile recipe
  ignores the variables result keys ignore (the tester gets their
  current values) and no longer re-probes every run when every build
  hook is a pub-cache package's and its installed assets are unchanged;
  red suites' durations rank the dispatch order too.

### Fixed

- analyze (plugin sidecar): a live host kept answering from what its
  plugins had cached of a file or directory they read (an export file, a
  directory listing) after it changed; it now restarts.
- test: a pub workspace member's keys no longer follow the paths its
  workspace's `pubspec.yaml`, `pubspec.lock` and `package_config.json` name
  (`lib/`, member directories): every suite keyed on every file of its
  package, so any edit reran them all.
- test: the stamp index keeps every file stamped in a run, not only those
  the post-run re-key stamped again.
- test (flutter): a guard whose URIs match no script the tester loaded
  is matched by file (symbolic links resolved) instead of counting as never
  loaded, so a program naming the file under another spelling (a symlinked
  path) no longer proves it unexecuted; a script whose file cannot be named
  leaves such a guard counted as run.
- test (flutter): a tester's guards are read once every isolate of the
  suite exited (a timer or callback can still run after its last write);
  isolates alive 5 s after the suite leave it unproven.
- test (flutter): a grouped red verdict matches a stock outcome only when
  their error events agree too (messages compared without the VM's
  private-name library keys, `_x@830009711`), not only their tests'
  results.
- test (flutter): the `pub get` skip digest covers the `pubspec.yaml` and
  `pubspec_overrides.yaml` of every path dependency, inside the workspace
  or not.

- analyze (official path): the plugin sidecar. On a workspace whose
  context-root `analysis_options.yaml` configures new-style `plugins:`,
  the resident daemon starts the analysis server under an options
  overlay with that section blanked (every line, column and offset
  unchanged) and runs the plugins in a dartq-hosted copy of the
  official `PluginServer` over the analysis roots instead of the whole
  pub workspace, with a file byte store. The two error maps merge per
  file — server rows, then plugin rows — through the existing report
  and faces. The host is built once per plugin set
  (`~/.cache/dartq/plugin-host/<key>`, keyed by the SDK, the plugin
  sources and every local plugin package's content) and shared by all
  worktrees; it absorbs edits as content overlays and file additions
  and deletions as watch events, so only the main server restarts on a
  move. Only the shape proven against analyzer 12.1 is admitted (Dart
  3.12 with `analysis_server_plugin` 0.3.14, a plain `plugins:` map of
  version/path sources, no plugins on the include chain, in nested
  options or under legacy `analyzer: plugins:`); anything else, a
  failed build or a host fault runs the server's own plugins as before.
  `--stats` names the state (`plugin sidecar on (host <key>)` /
  `off (<reason>)`), `DARTQ_PLUGIN_SIDECAR=0` or
  `analyzer.official.plugin_sidecar: false` turns it off, and answered-
  turn records key on the mode and host.
- analyze (official path): the plugin sidecar's hardening. Every request
  re-stats the host's plugin sources (path plugins and their local path
  dependencies, inside the analysis roots or not): a changed key stops
  the host and rebuilds it in the background while the main server
  keeps serving. Host artifacts are `<key>-<lock>`: the `pubspec.lock`
  the build resolved is a second key, so different resolutions never
  share an executable. Host requests are bounded by their work
  (handshake 30 s, first analysis 10 min, incremental 1 min + 1 s per
  file) and a request waits at most 5 min for a build; past a bound the
  host's process tree is killed and the server runs its own plugins for
  that request, a build in flight landing for a later start. Only fixed
  build failures (a non-zero compile, an unverified pair) persist as
  `<id>.failed`; timeouts, crashes and network failures retry after 10
  min. `dartq cache stats|gc` report and collect the hosts
  (`plugin-host` face, byte stores included, least recently used first
  down to 4 GiB, never a host in use); the daemons' disk budget pass
  collects them too.

### Changed

- analyze (official path): adding or deleting Dart files no longer
  restarts the resident analysis server. Every Dart file under the
  analysis roots carries a content overlay from the server's first roots
  assignment, so the server's own file watcher never takes the
  `AnalysisDriver.removeFile` path (which drops every file state and the
  linked library context); additions push an add overlay, deletions
  remove theirs past a 200 ms window for the server's watcher, and one
  `busy → idle` cycle completes the ask, as for an edit. The start
  overlays are checked once against the freshness baseline (a file read
  under another stat is pushed again, a file the baseline does not track
  leaves the overlays). Only an analyzer input change, or the deletion of
  a file under the roots that holds no overlay (not UTF-8, or past the
  256 MiB overlay budget), still restarts the server. On a large Flutter monorepo's
  2,820-file package an addition or deletion answers in about
  0.4–0.8 s instead of 13.6–17.1 s; parts, generated files, directories
  and mixed rounds take the same path.
- analyze (official path): the idle verification walk (at most every
  5 min after 30 s idle) runs on its own thread beside the analysis
  instead of ahead of it; a divergence restarts the server before the
  answer.

### Fixed

- analyze (official path): the watch trust window is gone. A quiet
  stream let a request answer from the journal without its cookie
  round trip, so an edit saved just before the ask, its event still in
  flight, was missing from that answer. Every journal request now waits
  for its own cookies (about 10 ms).

## [0.1.30] - 2026-11-19

### Fixed

- P0: `.fvmrc` now parses the JSON shape fvm 3.x/4.x actually writes —
  `{"flutter": "<version>"}` — instead of treating the whole file as a
  bare version string. 0.1.29's bare-string reader missed every
  real-world project's pin, printed a bogus "not installed" note naming
  the file's JSON text, and fell through to `PATH`. Legacy bare-version
  files still resolve; a `flavor` declaration prints one note and falls
  through rather than silently mispicking (#4357).

## [0.1.29] - 2026-11-18

### Added

- fvm surfaces, two faces over one layout source. The project `.fvmrc`
  now participates in every toolchain resolution: it walks cwd-to-root
  and lands between the explicit pin/environment override and the PATH
  scan on `find_flutter`, `find_dart`, and `resolve_sdk_root`. First
  `.fvmrc` wins; an empty or unreadable pin is skipped; a pin naming an
  uninstalled version prints one stderr note and the walk continues —
  dartq never hard-fails on a version the host does not have. Alongside,
  `dartq fvm flutter <args…>` and `dartq fvm dart <args…>` pre-clap
  dispatch pins the fvm chain (`.fvmrc` → `~/.fvm/default` →
  `~/fvm/default` → PATH last resort) while `build_cache.flutter` still
  wins; `dartq fvm dart analyze` re-enters dartq analyze, every other
  dart verb execs the resolved binary, and a bare `dartq fvm` exits 64
  with the supported-verb line. The fvm layout facts
  (`fvm_version_dir`, `fvm_default_root`) move to `dartq_toolchain` so
  the `sdk: fvm:<v>` locator, the `.fvmrc` walk, and the `dartq fvm`
  face share one source; the locator keeps its uninstalled→modern-path
  posture so the axis loader still reports `sdk_unavailable` (#4356).
- CLI: `dartq session start/status` rows now print the resolved SDK's
  `sdk_version` leg beside `sdk` — the version file's first line, not
  the fvm layout's directory name, so an fvm-managed SDK reads `3.13.7`
  (the Dart version) next to `~/fvm/versions/3.47.9/...` (the Flutter
  release it embeds) instead of two conflicting facts (#4341).
- CLI: `--metrics-json` exposes the per-run direct-drive legs and
  `--stats` reports the direct-drive truth — the analyze face now
  attributes time to the path it actually took (resident serve vs.
  daemon fallback vs. in-process direct drive), not a blanket engine
  clock (#4331).
- Semantic: the annotation, pattern, const, and inference surfaces get a
  faces window — every `p.C` resolution now reports its full verdict
  class across the four surfaces (var-init, argument,
  field/ctor-initializer, return) through a single registration pass
  (#4294, #4304).
- Parser: the metadata anchor law and constructor-head recovery shape —
  annotations that would previously collapse to the next token now
  anchor to their own range, and a malformed constructor head recovers
  into the shape the oracle reports (#4342).
- Engine: canary coverage for the non-constant set element and
  strict-inference creation faces — pins the surfaces the conformance
  sweep hits so a future change cannot silently reclassify them
  (untracked test additions, #4299-class canary).

### Fixed

- Semantic: a primary constructor's `errorRange` now anchors to the
  owning declaration — previously a miss on the primary-ctor name could
  attach the error to the class header and mis-report the range oracle
  emits (follow-up to the ctor-head anchor law).
- Daemon: the watch tests are hardened against fseventsd's first-batch
  lag — the harness now tolerates the macOS watcher delivering its
  initial event batch slowly instead of racing a fixed window (#4350,
  #4351).

## [0.1.28] - 2026-11-16

### Fixed

- P0: the `lon` renderer no longer panics on large outputs — the
  diagnostics document streams row-by-row through a fixed-schema emitter
  (`write_diags_lon`), so no serde value graph exists to trip the codec's
  1M-element budget; 462k rows render rc=3 (oracle exit semantics)
  instead of the rc=4 crash across resident, re-elected, and in-process
  layers (#4322).
- Semantic: resolved prefixed types (`p.C`) now report their full verdict
  set (var-init, argument, field/ctor-initializer, return, generic arity,
  receiver misses) through a single `head_container` resolution funnel;
  unresolved `p.X` keeps the Invalid-lattice posture. The pending-prefix
  latch is now a stack keyed on the completing token's range, fixing
  nested `p.C<p.D>` type-argument heads (#4320).
- Test: the panicking-answer-worker daemon test is deterministic (the
  probe group's serving thread leaves the job queue to its spawned
  workers — the spawn race could starve the trigger under suite
  parallelism) (#4327).

### Changed

- Performance, official answer path: probe metrics leg (866 ms on the 48k
  stamp walk, previously hidden in total), record persist deferred past
  the client-visible reply, two-run socket emit killing the 216 MB frame
  stitch, payload-only warm serve (one positioned read), and parse-once
  ingest of 48k analysis.errors lines (#4324).
- Performance, snapshots: per-entry snapshot writes fan out through
  rayon (48k atomic writes on the engine cold path), format-preserving
  (#4325).
- Performance, registration: `register_file`'s element-model walk (16% of
  diagnose worker-time at 107k files) freezes into shared per-file plans
  replayed per library, byte-equivalent by construction (#4330).
- The per-run fallback no longer spawns a `dart analyze` child: when the
  daemon cannot serve, the client directly drives one analysis server
  through the daemon's own launch machinery — the last dartdev-layer
  surface is gone (#4329).

## [0.1.27] - 2026-11-16

### Added

- Official-face `--metrics-json`: ten resident timing legs (server spawn,
  roots, first pass, freshness, report, record persist, daemon total) on
  `dartq analyze`; the metrics ride a separate answer that records never
  store.
- Engine-face execution of `analysis_server_plugin` plugins declared in
  the top-level `plugins:` section: bootstrap mirrors the upstream
  synthetic-package generator, findings weave into analyze answers under
  the plugin's plain code name, and spawn failures surface as
  `dartq/plugin_crashed` rows (#4312, #4319).
- Daemon whole-root analyzed-set contract: package roots union discovered
  nested self-resolved context roots, carved out of the enclosing walk —
  the analyzed-set face whose oracle is analysis-server behavior on
  identical `setAnalysisRoots` (#4315).

### Changed

- Nested pub workspaces analyze every file exactly once: the official
  face normalizes analysis roots to a canonical non-overlapping ancestor
  set before `setAnalysisRoots` (nested A/B 1.30s -> 0.68s, rows
  set-equal with `dart analyze`; non-nested corpora byte-identical)
  (#4311).
- Plugin cold start drops from 6.7-18.5s to 0.13-0.15s per spawn via a
  trained app-jit snapshot (content-keyed, source fallback, kill switch)
  (#2748).
- Written annotations that resolve to no type decide assignability both
  ways instead of suppressing: the `Ty::Invalid` lattice lands with the
  assignable entry fold, the armed-ty latch over unresolved type uses,
  Invalid-receiver silencing of `undefined_*` lookups, creation-receiver
  type-argument substitution, and instantiate-to-bounds for bare generic
  typedef closures (#3544, #3771, #3545).

## [0.1.26] - 2026-11-15

### Added

- Opt-in serve-early daemon mode (`dartq daemon --serve-early`, stdio
  daemon face): per-file `dartq/analyze` answers while the workspace is
  still settling — the asked files' rows come back ~7× sooner than the
  full settle (5.8 s vs 42.3 s first answer on a 1,338-file workspace
  with persisted facts, debug build), and every early answer carries a
  `settle: "may-precede-settle"` marker on the envelope only. Off by
  default; with the flag unset the wire bytes are identical (#4268).

### Fixed

- The record element check is no longer peeled away: a record literal
  `(a, b)` used as a typed list's element is the element itself, not
  parenthesized trivia, so `list_element_type_not_assignable` now
  answers record-vs-record shapes (arity, per-slot order and types,
  named-field sets); `()` reads as the empty record (#4288).
- Member sends on locally-typed receivers (`c.m()` where `c` is a
  parameter or local with a declared type) now answer the member's
  declared return type — the receiver's full written type seeds the
  container's type parameters (`Map<String, Object?>.remove` answers
  `Object?`), and spread/for-in/`yield*` operands over such calls stop
  missing the oracle's rows (#4287).
- The initializer face's collection lattice no longer collapses diverse
  leaf joins to `Object`: it mirrors the direct face's exact join
  (`{1, null}` reads `Set<int?>`, `{p, true}` reads `Set<Object?>`,
  function/record forms keep their shape), and an `if`-led map entry
  splits at its branch entries before the per-slot colon
  (`{if (c) 1: 'a' else 2: 3}` → `Map<int, Object>`) (#4128).
- Spread, for-in, and `yield*` operands over bare top-level calls no
  longer miss the oracle's rows: the send close's static type survives
  the row-stack drain in a callee-offset-keyed side table that the
  operand ladder consults first (#4282).
- Typed-literal group capture no longer assumes the group closes right
  before the bracket: the `<`'s own balance is walked, so spaced and
  nested spellings (`<List<int>> [1]`) parse their written argument; and
  a spread of a bare in-scope type parameter folds the set-or-map
  ambiguity the way upstream's empty-info fold does (`{...t}` with
  unbounded `T` → `Map<dynamic, dynamic>`-shaped ambiguity verdicts)
  (#4036).
- Nested collection literals descend through typed contexts: when an
  outer check (map value, list/set element) meets an inner literal, the
  inner literal now receives the inner context type and the existing
  checks recurse (`<List<int>, Map<String, int>>{[1]: {'k': 'c'}}`
  answers the inner entry's wrong value). A new set-element face is
  promotion-aware about its blindness: nullable declared leaves that a
  flow promotion could narrow decline the check instead of
  under-reporting (null literals, non-nullable and `?`-marked leaves
  still answer) (#4289).
- Promotions over heads the unit's own resolution cannot attribute are
  now adjudicated by class instead of refused outright or stepped over
  wholesale: a bare cross-file name collision that the analyzed library
  resolves to one visible declaration steps optimistically (the legacy
  fold's first-writer-wins registry slot no longer blocks the guarded
  branch's member reads), a prefixed (lossy) spelling keeps the strict
  refusal — except promotions from top standing types (`Object`,
  `dynamic`), which are valid for every tested spelling — and a
  genuinely unattributable head answers no promotion, so member rows
  land on the declared type exactly as the oracle's `InvalidType`
  reference behaves at sound language versions. On the 1,338-file
  corpus this removes 8 dartq-only rows (0 added, every removal
  oracle-arbitrated; the corpus byte gate is md5-identical after the
  class split) (#4294, #4304).
- Literal-element assignability is now promotion-aware: set, list, and
  map-entry emitters no longer judge a potentially-nullable leaf on its
  parse-time declared face — the candidate defers to a post-parse pass
  that re-asks the question against the leaf's flow type (promotion
  fact, else the flow read, else the declared face; undecidable
  abstains). A promoted leaf stays silent, a genuinely un-promoted
  nullable leaf reports exactly the oracle's row, and `null` literals
  and `?`-marked leaves keep their verdicts. On the 1,338-file corpus
  this removes 45 dartq-only false positives (0 added, every removal
  oracle-arbitrated) (#4293).

## [0.1.25] - 2026-11-14

### Fixed

- Record types are first-class in the engine's annotation capture: a
  record type inside a generic annotation (`List<(int, int)>`) no longer
  loses its written arguments to a poisoned capture sink, so for-in
  record destructuring and pattern dispatch read the real field types
  instead of degraded leaf reads. A sibling fix stops the spread-element
  face from typing a send by its first argument's nullability (a call's
  argument-list parens are no longer mistaken for an expression group).
  On the 1,332-file corpus this removes 130 dartq-only false positives
  (0 added rows, every removal oracle-arbitrated) (#4279).

### Performance

- The engine's cold analyze at monorepo scale is 2.3–2.6× faster: the
  supertype-closure fixpoint used to re-scan every registered file in
  every round, per library (rounds × reach × libraries — the super-linear
  term behind 2,940–3,275 s at a 107k-file monorepo). Scans are now
  once-per-(file, owner) with a shared, parallel-precomputed ClosureEdges
  table replayed per library (built only for dirty batches ≥ 64, so
  incremental daemon turns never pay O(workspace)). Full-107k
  2,940–3,275 s → 1,279 s; the 500 MB output envelope stays
  byte-identical (md5-equal to the pre-fix manifest) (#4283).

## [0.1.24] - 2026-11-13

### Added

- Persisted answer records for the resident official face: a successfully
  served analysis now persists its exact rendered bytes plus a read-only
  stamp set of the tree (dev/ino/mtime_ns/size), and a later run over a
  byte-identical tree — even after the daemon died — serves the record
  with no `analysis_server` spawn at all. Whole-repo re-run cold on a
  452k-LOC corpus: 10.24 s → 0.10 s (~100×), output md5-equal across
  cold, record-served, and kill-switch runs. Records live under the cache
  dir with a 2 GiB per-dir cap and a startup LRU sweep; disable with
  `DARTQ_ANSWER_RECORD=0` or `analyzer.official.answer_records: false`
  (#4278).

### Changed

- Resident analysis now pools by default: every `dartq analyze` request —
  file, directory, package, and workspace aims alike — joins the shared
  SDK-keyed pool daemon instead of spawning one daemon and one
  `analysis_server` per roots set. A multi-aim run over N file or
  package roots previously paid N daemons/N servers (~6.5 GB peak for five
  file aims on a 49k-file corpus); the pool holds one daemon and one
  server serving all aim roots through `set_roots` (~1.7 GB) with
  byte-identical answers (#4267). Set `DARTQ_POOL=0` (or `false`/`no`/`off`)
  to force the per-roots daemon, or `analyzer.pool.enabled: false` in
  `dartq.yaml` for a config-level opt-out; `DARTQ_POOL=1` overrides the
  config back on. The pool capacity defaults to 16 aim roots per server
  (`DARTQ_POOL_MAX_ROOTS` or `analyzer.pool.max_roots` to tune, clamped
  1–64).

### Performance

- The watch trust window engages on the first proven event-stream round
  trip instead of requiring a 10-minute punctual streaming streak: a
  fresh daemon skips the per-ask fseventsd cookie barrier (the 23–31 ms
  dominant leg of a 30–50 ms warm turn) as soon as its first barrier
  succeeds, and a missed bound that a straggler delivery then proves
  alive no longer restarts doubt. Stream restarts, stale proofs, and
  doubt conditions still drop trust to zero immediately (#4262, #4264).

### Fixed

- Resident shedding fires only on a real memory shortfall: the ledger
  and standby-server eviction arms no longer treat a macOS kernel
  memory-pressure warning at 43–53% free memory as an emergency, so five
  coexisting analysis servers no longer trigger an eviction storm that
  cold-restarts daemons mid-benchmark (the real-box 89–105 s "incremental"
  steps that should have been 0.06 s), while a genuine critical-pressure
  reading now bypasses the debounce and evicts on the first sample
  (#4266, #4267, #4272, #4274).
- Resident frame bodies are capped at the face-class 1 GiB limit before
  allocation: an oversized length prefix fails as a malformed frame
  instead of attempting the allocation (#4272).
- The engine answers sidecar directory counts against the store byte
  budget and is swept with it — dead records, tmp debris, and
  oldest-mtime LRU — so a long-lived cache cannot grow past its budget
  through record churn (#4272, #4273).
- The engine face's 0.1.21→0.1.23 row drift on a 1,332-file corpus was
  decomposed row-by-row with oracle arbitration at 3.13.7: 103 removed
  rows confirmed as correctly eliminated false positives, and 57 added
  regressions root-caused and fixed — composite-initializer starvation
  (`final x = c ? a : b` binding inferred locals at the parse-time LUB),
  the written-arg creation face declining drift-codegen type args,
  junction-operand promotion misses, and a synthetic `FutureOr` scope
  gate. The non-record pattern dispatch was re-pinned to the oracle's own
  `Object?` leaf answer; the degraded record element face
  (`List<(int, int)>` splitting into leaf reads) remains a tracked gap
  (#4265, #4279).

## [0.1.23] - 2026-11-13

This section consolidates everything unreleased since 1.0.0: the 0.1.18
through 0.1.22 maintenance releases carried their changes without
changelog sections (see git history), and 0.1.23 ships the resident
performance batch (#4220–#4261) on top.

### Added

- `--scope file|dir`: file and directory aims resolve to the oracle's own
  analysis universe — the aim paths become the resident server's
  `included` set verbatim, exactly what `dart analyze <paths>` opens. In
  single-pubspec repos the default posture picks this tier for file and
  directory aims automatically (`--scope package` and `--scope workspace`
  keep their universes; `--scope dir` spells the tier alias). Measured:
  single-file cold 9.5 s vs 78 s package-tier at a 49k-file corpus (8.2×),
  32-file module dir aim 0.90 s vs 5.98 s (6.6× median), oracle triple-set
  parity on nine legs including a 25,903-row whole-repo leg (#4250, #4255,
  #4261).
- The answered-turn envelope probe runs before engine assembly on the
  one-shot `--engine dartq` face: a re-ask over an unchanged tree serves
  the previous run's rendered stdout without `Engine::new`, the stores, or
  any later phase ever running; warm one-shot turns 118 → 100 ms (#4260).

- Generated SDK facade tables: `tools/sdk-faces-gen` extracts two checked-in
  tables from the oracle SDK in one pinned run — the flat 50-entry `dart:`
  library existence table (`crates/dartq-sdk`) and full top-level export
  faces for the 25 public `dart:` libraries, 1551 names
  (`crates/dartq-engine`'s `SDK_LIBRARY_FACES`) — replacing the hand-grown
  samples; SDK-rooted `uri_does_not_exist` and `undefined_annotation` false
  positives are gone (#2005).
- `dartq rename` — rename one symbol across the analyzed workspace (the dry
  run prints the machine-readable edit set; `--write` applies it in place,
  refusing files outside the workspace).
- Diagnostic context messages: diagnostics the oracle annotates with
  `contextMessages` now carry the related info, wired per code for every
  code whose context the engine already computes; census rows without
  engine-computed context stay unwired rather than fabricating rows or
  anchors (#1798).
- Library-URI face: the resolution library graph builds a file→library
  reverse map when the graph finishes, and the analysis face answers
  `library_uri`/`uri_of_file` queries over it (`None` for files outside
  the indexed universe) (#1900).
- Daemon session memory posture: a session-wide ceiling of 262,144 live
  paths gates path admission — admissions beyond it are rejected with a
  structured error plus one residency-degrade line, and legitimate
  corpora never reach the ceiling — and the memory-budget reporting now
  includes structural residency (file-table and string-table bytes)
  (#1887).
- Daemon completion faces: `dartq/completion` and `dartq/resolveAt` answer
  over the analyzed view — fifteen served `dartq/*` request methods
  (#1569).
- The built-in fix table grew to 232 anchored fixes (130 lint, 42 semantic,
  60 parser sources).
- Five previously fact-bound lint fixes gained rewriters —
  `avoid_function_literals_in_foreach`,
  `prefer_for_elements_to_map_fromIterable`, `sort_child_properties_last`,
  `unnecessary_underscores`, and `use_key_in_widget_constructors`; the fix
  table's 232-entry count is unchanged (#1883).
- Resolved type operations for flow analysis: per-library `LibraryTypes`
  snapshots feed a `TypeOps` back-end through the flow layer's mount seam —
  sealed-scrutinee exhaustiveness answers across imports, the six base ops
  resolve every recorder-observed name, and `is!`-promotion factors generic
  receivers through their written argument trees (#2204).
- Clause trees for generic subtyping: per-clause captures (type
  parameters, supertype spellings) travel through the library snapshot
  into `is_subtype_typed`, so subtype and promotion verdicts penetrate
  written type arguments per clause instead of comparing bare heads;
  the flow model's four base sites consume the typed seam and
  `try_promote` keeps the strict `is_subtype(t, f) && !is_subtype(f, t)`
  gate (#2204).
- Clause-tree producer in the engine pipeline: a focused parser-listener
  pass builds the per-clause capture trees for every generic header
  (gated by `clauses_a_generic_head` with recovery-aware bail-outs) and
  the pipeline swaps them in through `build_with_clauses` (#2229).

### Changed

- The resident answer path serves wire bytes, not re-serialized values:
  the session answer cache stores the serialized frame (`Arc<[u8]>`) at
  store time and splices it verbatim on hits — a hit is an arc bump, the
  daemon-internal serve cost dropped 2.8× and per-turn megabyte-class
  clone+serialize allocations are gone (#4240, #4258).
- Warm freshness: the freshness/discovery walk arms before the server
  roots leg (background priming, `arm-before-take`) and a continuously
  healthy stream with an empty journal serves from the journal verdict
  without the cross-process cookie barrier — the barrier leg is 139 µs
  (was ~27 ms), and any doubt (timeout, young stream, non-empty journal,
  stream restart) takes today's full barrier path (#4252, #4259).
- Daemon bookkeeping: per-answer peak/state file rewrites of identical
  bytes are elided (peak writes only on change, touches are mtime-only),
  and one analyze invocation discovers `dartq.yaml` once instead of six
  times; the resident frame reader consumes headers in one buffered scan
  (30 reads/turn → 1) and the CLI's root walks are memoized per
  invocation (4 analytic walks → 2) (#4257, #4260).
- The CLI consumes the resident answer frame by splicing, never parsing:
  the routed stdout body is located in the raw frame (memchr) and
  unescaped in place — warm turns at a 45.9 MB output run 66.7% less CLI
  RSS (174 → 58 MB) with the syscall-side CPU halved; small aims stay in
  the 30–50 ms class and the routed==cold money pins hold on every format
  (#4190).
- LSP wire types migrated into the daemon crate (#1680).
- The daemon's `uri` module moved into `dartq-commands`; the daemon re-exports
  it, so `dartq_daemon::uri` keeps resolving (#1680).
- The resident RPC face: diagnostics pushes arrive as `dartq/diagnostics`
  notifications (no `version` field — a push is a pure diff against the
  baseline); client edits report through the `dartq/sync` notification
  (`{paths: [...]}`, disk truth only); request cancellation is the
  `dartq/cancel` notification (`{id}`). The `dartq/*` request methods and
  the `dartq/overlay.*` faces are unchanged (#1680).
- The lint registry grew 276 → 279 rules (the analyzer pubspec-validator
  diagnostic mirrors).
- `analysis_options.yaml` semantics: include chains, `analyzer.errors`
  severity remaps, `exclude:` globs, and `INCOMPATIBLE_LINT` diagnostics
  for incompatible rule keys.
- Ten Flutter-family lint rules over framework-creation and widget chains
  switched to negative-identity refutation: framework identity is refuted
  through the parsed resolution queries — constructor resolution,
  declaration-binding lookups, and supertype-head checks in the oracle's
  decision order — instead of assumed from name shape, so identically-named
  application classes no longer false-fire; targets that stay unresolvable
  keep the `semantics: none` fallback (#1899).
- Lint rows that fire after the engine's tail window are recorded and
  re-joined by the shell instead of dropped (`unnecessary_ignore` and its
  late-join family), and the family's rules register unconditionally in
  the official posture (#1904).
- `comment_references` gains its resolution face: doc-comment references
  resolve against scope, members, inheritance, and extensions in upstream's
  decision order — confident misses report, undecidable references stay
  silent (#1903).
- Function-type substrate: `Ty::Function` shapes are interned and persisted
  (facts-shape v12, signature v7); `avoid_types_on_closure_parameters`
  resolves assignment/callee-formal targets and `prefer_initializing_formals`
  decides through resolved types over the assignability lattice, keeping
  spelling equality as the unresolvable fallback (#1926).
- `--[no-]fatal-warnings`: when spelled repeatedly, the last spelling now
  wins, matching `dart analyze`'s argument handling (#1910).
- `dartq compatibility` is the subcommand's primary spelling; `compat`
  remains as a hidden alias (#1776).
- Flutter framework lint rules: the structural refutation gates hoist ahead
  of framework-spelling resolution and share a per-run refutation memo,
  cutting repeated resolution work per widget-creation row (#1914).
- The semantic diagnoser, the lint rules, and the fix engine now live as
  module trees (`diagnose/`, `rules/**`, `fix/`) instead of three monolith
  files — a pure layout split proven by exact test-count no-op runs; the
  thin module roots stay in place until the final verified checkpoint.

### Removed

- The daemon's LSP provider shell (11 provider modules plus their test
  files): the daemon now serves the resident RPC face only — AI-first CLI
  focus (user directive, 2026-10-16) (#1680).
- The daemon's LSP lifecycle and document-sync frames: `initialize`,
  `initialized`, `shutdown`, `exit`, `textDocument/didOpen`,
  `textDocument/didChange`, `textDocument/didClose`, and `$/cancelRequest`
  are gone; the server is ready at startup and a client close (EOF) is the
  session's only end signal (#1680).
- The `analyze --format=lsp` CLI spelling (#1682).

### Fixed

- Parser recovery anchors: eight same-anchor dual `expected_token` faces now
  anchor at the next token — operator keep-list parity (`??`, `&&`, `||`,
  `++`, `--`, `..`, `??=` are no longer swallowed at recovery), spill
  relocation to the next non-zero-length token, and the second-separator
  anchor rule — and a zero-width synthetic `got` in the missing-identifier
  face anchors at the following non-zero-length token (#2024).
- Parser modifier faces: function-typed parameters consume and record
  `var`/`final` (a seven-row recovery cascade dies structurally), and the
  final-parameter acceptance face no longer diverges on the
  `avoid_final_parameters` corpus file (#1999).
- `// @dart` overrides below the 2.12.0 language-version floor report
  `illegal_language_version_override` at the comment lexeme (the override
  still takes effect for the run, as in the oracle) (#2044).
- Scanner diagnostics: identical rows collapse at the finish pass — the
  oracle's `Set<Diagnostic>` equality on code, span, and message — and
  `illegal_character` messages come from a single registry template with
  decimal UTF-16 code-unit arguments, matching the oracle's rows (#2048).
- Identical lint rows collapse at the run's aggregation tail — rows sharing
  rule, span, and message surface once, the upstream diagnostic-set
  equality — so two rule shapes firing the same expression no longer
  duplicate (#2061).
- `avoid_final_parameters` gates on the primary-constructors language
  feature, mirroring the upstream rule's own gate (#1999).
- Part-of name-form fall-through no longer reports when the part's library
  name already equals the including library's — the equal-name case never
  reaches the upstream emit (#2068).
- `no_self_assignments` and `parameter_assignments` now resolve their
  left-hand runs under flow-parent non-block bodies (`if`/`while`/`for-in`
  arms, guard cases): the operand run restarts after the header rows
  instead of absorbing condition fragments (#2028).
- Nine more semantic fixes served on the fix table (combinator
  show/hide duplicates and undefined names, `duplicate_import`,
  `import_of_non_library`, override-annotation removal, getter-invocation
  parentheses, `required` insertion) — semantic partition 42 → 51 (#2069).
- Fix computation no longer panics on an unterminated string literal with a
  pure-quote lexeme: the operand segmentation drops the fix instead of
  slicing an empty range (#2071).
- Directive `data:` URIs: the parsed scheme no longer carries the trailing
  colon, matching the oracle's scheme form (#1906).
- Expression-face diagnostics inside string interpolations: interpolation
  child rows are kept as residue when the literal's row completes, so
  diagnostics anchored through the interpolation node — undefined
  identifiers and friends — report at their own anchors instead of
  vanishing (#1902).
- Fix-application spans: the shared bracket matcher counted closers and
  sought openers asymmetrically, drifting replacement spans out of sync
  whenever they crossed a nested brace — the counting is now symmetric;
  and the `for_in_from_for_each` rewriter's replacement now includes the
  call's closing parenthesis (#1911).
- Interpolated string literal diagnostics seal at the closing string
  segment, matching the upstream parser's `endLiteralString` contract;
  completion rows span the full interpolation extent (#1916).
- Lint semantic queries now use UTF-16 coordinates end to end — on sources
  with non-ASCII content (comments, strings), query spans previously
  overshot their rows and could silently miss or mis-position lint
  reports (#1909).
- Lint query-range fixes: `no_dynamic_casts` re-collects declaration-face
  rows from the initializer (stale flattened rows no longer suppress
  reports) and admits return targets per upstream (any non-dynamic,
  non-Object? target, async-flattened); `prefer_contains` scans the full
  variable-declaration range, so collection expressions past the old
  sealed range no longer silently miss reports (#1907).
- Non-parameterized typedefs now capture their right-hand type and fold
  through `type_of` and binding positions, so `unnecessary_type_check`
  matches `dart analyze` on alias-typed formals (#1925).
- The framework-spelling refutation memo is now cleared at each lint-run
  boundary — batch runs over same-length files no longer risk inheriting
  a previous file's refuted verdicts (silent missed/false lint reports)
  (#1939).
- Unterminated block doc comments no longer crash the run: the
  `comment_references` rule sliced the comment body at `len - 2`, which
  for the scanner-recovery lexeme of a `/**` without a closing `*/` can
  land mid-UTF-8-char — a CJK doc-comment opener lexeme (`/**` followed by CJK text) with the rule enabled
  panicked with a char-boundary error instead of reporting (#1956).
- `comment_references` doc-reference resolution now recognizes the implicit
  `Object` members (`toString`, `hashCode`, `runtimeType`, `noSuchMethod`)
  on resolved containers — bare `[toString]` and qualified `[C.toString]`
  references no longer produce dartq-only reports where `dart analyze` is
  silent; extension-name heads (`[E.foo]`) resolve through the existing
  dual-registration and are pinned (#1952).
- `comment_references` now reports two-part references whose head resolves
  to a non-container, non-TypeAlias declaration — a top-level function or
  variable, a type parameter, or an import prefix (`[f.foo]`, `[v.foo]`) —
  as unresolved, matching the upstream analyzer's two-component resolution
  behavior (#1977).
- Extension applicability is a set: a face reachable through several routes
  (own unit, unit files, import edges) enters the application pool once;
  `on`-clause arguments gate applications through the oracle's subtype
  test; chained receivers keep their element types (#2207).
- `@docImport` URI validation reports
  `uri_does_not_exist_in_doc_import` through the production pipeline, one
  row per coded directive, on the selected configuration's literal
  (#2199, #2206).
- Object-pattern heads push their type-name rows, so dot-qualified and
  bare pattern heads diagnose through the type-use face like the oracle
  (#2184).
- Guards under labeled statements scope to their own span and stop leaking
  into enclosing statements (#2221).
- Sealed-class override folding: enum targets and non-abstract concrete
  targets keep their concrete verdicts, and a sealed direct superclass
  takes the abstract branch (#2202).
- `dart:js_interop` extension faces apply off checked-in declarations
  instead of missing silently (#2220).
- `await` flattens the operand type one level through the type system's
  `Future`/`FutureOr` unwrap, preserving nullability (#2223).
- Nineteen SDK interfaces (`FormatException`, `Match`, `RegExp`, the
  `Stream` family, `SocketException`, `IOSink`, …) carry their member
  faces into the override check, and `(x as dynamic).member` receivers
  keep the operand's type instead of collapsing to `bool` (#2213).
- Pattern-arm variables scope to their arm — post-switch reads no longer
  bind arm variables, receiver-position reads (`v.m = 1`, `v.m++`) keep
  the local alive, and trailing same-line `// ignore:` comments suppress
  `unused_local_variable` (#2189).
- Primary-constructor declarations feed the declaration collector through
  the parser mux, so production `Container` constructor faces populate for
  classes, enums, and extension types alike; extension-type invocations
  are pinned to the oracle's contract (#2212, #2226).
- The cast bool-latch no longer roots at `bool?`-blind gates, and frozen
  interface member verdicts (Defined/Absent/Unknown) report per member
  instead of blanket-suppressing (#2225).
- Named-argument checks compare the formal's public name
  (correspondingPublicName), cascade targets latch their receiver across
  the chain, and type-argument depth stays guarded against regressions
  (#2214, #2194).
- Const-eval faces: duplicate const map keys compare bytes (UTF-16→byte
  conversion kills phantom equal_keys), the callee-pop guard survives
  nested argument groups, const method invocations evaluate their
  receiver split, and the site-default latch drains at finish
  (#2187, #2194).
- `ignore:` citations join the canonical diagnostic name, so
  case-variant spellings of the same code suppress the row they target
  (#2137).
- On-face member scope resolves through the constraint union: mixin `on`
  constraints and extension extended types surface their members to bare
  and `this.`-receiver accesses inside the body, with honest
  Found/ChainBroken/Missing verdicts per member (#2186).
- Override checking requires the inherited concrete implementation's
  provenance (implements-reached hits no longer count), and InvalidType
  heads at top-level granularity take the oracle's lenient posture
  (#2192).
- Async return checking follows the analyzer's futureValueType
  three-branch matrix — `Future<T>`/`FutureOr<T>` unwrap one level,
  `dynamic`/`void` pass through, everything else checks against
  `Future<Object?>` (#2224).
- Extension types resolve their member faces through the resolved-kind
  lens (class-family codes for unresolved heads), frames carry their
  extension-type context, sealed dedup no longer double-reports, and
  `this`-captures bind per the oracle (#2218, #2222).
- A bare miss inside an extension-type body names the extension type's
  head (`undefined_method` on `E`, never the context-free
  `undefined_function`), and the sealed-contract fixture declares its
  foreign spellings so the mismatch stays real after the InvalidType
  leniency (#2227, #2228).
- `this`-receiver decidable misses inside mixins and extensions report
  naming `this`'s static type — the mixin itself, or the extension's
  `on` type; unresolved on-names stay record-only like the oracle's
  InvalidType extendedType (#2230).
- Parser const destructuring-target faces: a const list/record literal
  LHS no longer rides the index-target admission and reports both
  assignment codes, and assignment-target reports anchor on the LHS's
  beginToken (`const (q,) = g()` 3:12 → 3:3, binary-tail anchors fixed
  for free) (#2157).
- Const-eval created states: unary `!`/`-`/`~` and boolean/conditional
  folds read the created container's InstanceState family (null throws,
  bool/int/num states fold to unknown constants, wrong families keep
  the type faults); literals inside redirecting/super constructor
  argument lists stop reporting non_constant_*_element; leading-dot
  shorthands stay silent (#2215).
- Invalid-type faces: names whose type verdict is missing intern
  `Ty::UNKNOWN` into flow arguments (the oracle's InvalidType) instead
  of materializing usable promotions, type-argument positions report
  `non_type_as_type_argument`, extension instance members spare only on
  element-attributed application credit, `for_in_of_invalid_type`
  follows the analyzer's `_checkForEachParts` decision order, and an
  unnamed extension's `this` binds through the frame-latched extension
  face rank (`extension on X?` keeps `this` nullable)
  (#2193, #2188, #2216, #2217).
- Core-type member faces carry their operator spellings (`+ - * % ~/`
  `<< >> >>>` over int/double/num/String/bool per the SDK declarations),
  so comparison and arithmetic invocations on core-typed receivers stop
  reporting `undefined_operator` (#2235).
- Unconstrained inference yields the lattice's unknown sentinel (the
  upstream `type_constraint.dart` posture) instead of the first
  candidate, and GLB merges join upper bounds by GLB rather than
  overwriting (#2234).
- Assignability: `S <: FutureOr<T>` holds when `S <: Future<T>` or
  `S <: T`, function signatures compare through strict slot subtyping,
  covariant argument legs compare element-wise, unknown/invalid record
  fields pre-scan as poison, and `Never` short-circuits async return
  verdicts (#2240).
- Composite boolean arguments keep their slot in the positional
  pairing: a comparison or lazy-boolean operand window answers `bool`
  at the composite's own extent instead of vanishing, which had shifted
  every later argument onto the wrong formal (#2245).
- Flow promotion for `var`-inferred locals whose initializer type
  carries type arguments: the initializer's nullable spelled face adopts
  whole (written argument tree included), the unresolved-nullable marker
  takes the marker promotion, and `??=` against a constructed RHS
  promotes through the invocation's written type-argument tree — no
  longer leaked into the next construct's type row (#2243).

### Performance

- The release binary ships mimalloc + thin-LTO/one-CGU/strip: steady
  resident daemon RSS settles at ~8 MB after a cold full run (220 MB-class
  before), the in-process peak is 211 MB, and the binary is 25.4% smaller
  (27.6 MB). Warm analyze turns run 30–50 ms end-to-end on the host face;
  cold resident starts are 33% faster on a mid-size project; the write
  path allocates 146× fewer bytes (24,014× fewer allocs) per recorded
  answer; ten cold runs produce one md5, warm==cold per set (#4220, #4246,
  #4252–#4261).
- Discovery collapses the per-package-root serial walk+read phases into
  one parallel fan-out plus one global 4096-file chunked load with the
  sorted enqueue order and first-error position preserved; the library
  surface merges reference listings in one sorted pass instead of
  per-(name, library) memmoves; L3 blob writes fan out over rayon with
  serial bookkeeping; the final oracle sort uses a stable parallel
  sort; removed-lint-use rescans run per-file in parallel with an
  ignore-free skip (#2209).
- Memory: `DARTQ_RSS_DECOMPOSITION=1` dumps ~20 exact/estimated byte
  families of the resident state, and the semdiag memo stores per-file
  use faces as sorted boxed slices instead of three hash sets
  (est. 30–60 MB at 100k files) (#2210).
- The lint fan-out reuses the semantic context's token table for its
  parse instead of re-lexing every semantic-lint file — one full scan
  less per file, posture-pinned by a const assert (#2233).
- Library surfaces store their columns as exact-sized boxed slices —
  residency bills the slice length, not the builder's capacity slack —
  and the engine reports ten more memory families (element models,
  index captures, postings, warm-start, session scratch) for a full
  residency census at 100k-file scale (#2236).
- `dartq test --flutter`: cached green verdicts replay across runs
  (the `DateTime.now`/`timestamp` reads move from `nondeterministic`
  into a separate `time_read` fact that `lib/` files are exempt from,
  taking a 203-suite Flutter corpus from 1/160 to 160/160 replayed);
  `stock_early` suites run concurrently with the grouped phase instead
  of serially after it; `dart_test.yaml` no longer forces whole-run
  delegation (selective `file_config` gate); tester-window prints no
  longer dirty the suite block. Measured on the corpus: warm 140 s →
  81.7 s, cold 166 s → 121.6 s, results byte-identical to
  `flutter test` (#2819–#2826).

## [1.0.0] - 2026-10-12

Initial release: a Rust-native re-implementation of the Dart analyzer's
diagnostic pipeline — scanner, parser, flow analysis, resolution, the
semantic diagnoser, and the lint engine — validated by differential
testing against `dart analyze` (Dart 3.13.1) as the oracle.

### Added

- **CLI** (`dartq`) with oracle exit-code tiers (0 clean/info · 1 fatal infos ·
  2 fatal warnings · 3 errors · 4 internal · 64 usage) across the faces:
  - `check` — scan + parse over a directory tree, machine output
    byte-compatible with `dart analyze --format=machine` (JSON alternative),
    `@dart` version-comment override rescan, `--metrics-json` run facts.
  - `analyze` — the full engine over a real package directory: pub faces,
    discovery, scan, parse, resolution, and the semantic/flow/lint
    diagnostic tiers; machine and human formats, `--overlay PATH=FILE`
    in-memory edits (stdin via `-`), `--memory-limit`, `--trace-events`
    JSONL engine events, and `--cache-size-limit` for the persistent
    content store.
  - `query` — symbol-index queries over the analyzed workspace: `symbol`,
    `references`, `callers`, `implementations`, `dependencies`, and
    `batch` (many symbols x kinds in one workspace assembly); machine rows
    or the frozen v1 JSON envelope.
  - `explain` — the one-stop JSON report for one symbol over the analyzed
    workspace (declaration, uses, imports, tests, dependencies).
  - `impact` — what a change to one file would affect: changed API symbols,
    semantic/transitive affected files, affected tests, environments.
  - `compat` — one file analyzed under several SDK roots (`--sdk-root`,
    repeatable, or `dartq.yaml` contexts) into a per-axis compatibility
    matrix with first-failure attribution.
  - `fix` / `assists` — anchored, drift-corrected fix application over
    built-in lint fixes plus plugin proposals (`--dry-run` proposes without
    writing), and report-only plugin assist queries for one location.
  - `index` — build the symbol index over the analyzed workspace and report
    what it built.
  - `daemon` — the resident JSON-RPC server over stdin/stdout (see below).
  - `version`.
- **Daemon** — dartq's RPC face over stdio: hand-written `Content-Length`
  framing, JSON-RPC 2.0, one client; the server is ready at startup and a
  client close (EOF) is the session's only end signal. Edits report through
  the `dartq/sync` notification (`{paths: [...]}`, disk truth only), merged
  diagnostic sets push as `dartq/diagnostics` notifications (a pure diff
  against the baseline), and `dartq/cancel` cancels a queued request.
  Thirteen `dartq/*` request methods mirror the CLI (`analyze`, `check`,
  `query`, `queryBatch`, `index`, `impact`, `explain`, `fix`, `assists`,
  `compat`) plus multi-agent overlay staging
  (`overlay.set`/`overlay.commit`/`overlay.clear`), delta `since` cursors,
  a `dartq/fixProgress` notification, and an optional poll-based `--watch`
  mode.
- Daemon multi-context serving and session runtime budgets: `--context`
  (repeatable `dartq.yaml` context labels served alongside the default
  context; with no `--context`, every declared context is served),
  `--memory-limit MiB`, `--cache-size-limit SIZE`, and
  `--trace-events PATH`.
- Per-context package universes: every analysis context (each package root
  with its own `.dart_tool/package_config.json`) resolves `package:`
  imports against its own package closure, never the workspace union —
  nested roots each see only their own resolved set.
- `analyze --format json`: the analyze face answers one single-line JSON
  envelope (the frozen analyze schema, v1) — the same producer bytes the
  daemon's `dartq/analyze` serves. The envelope carries diagnostics only:
  workspace advisories (stale/missing/corrupt `package_config.json`) print
  as one line on stderr ahead of it.
- **Scanner** — full Dart 3.15 tokenizer: single pass, no backtracking, the
  `@dart` version-comment window, and error recovery to a linear token
  table plus syntax diagnostics.
- **Parser** — fault-tolerant recursive-descent parsing of the full Dart
  3.15 grammar, with recovery aligned to the official parser's decision
  order, emitting a parser-event stream over the token table.
- **Diagnostics** — stable diagnostic code registry and `machine`/`json`
  writers byte-compatible with the oracle's formats. Codes are aligned per
  face — scanner/parser, compile-time/semantic, and lint — against the
  oracle release's own generated code tables, then confirmed by live
  machine-row probes against `dart analyze`; the three faces meet in one
  registry.
- **Semantic and flow analysis** — element/reference/symbol arenas, the
  type-system surface (canonical interning, subtype/assignability, least
  upper bound), and the semantic/flow diagnostic families: undefined
  identifiers and members, wrong-number-of-arguments/type-arguments, the
  part/part-of family, duplicate definitions, class-modifier decisions, and
  dead-code/reachability with oracle-anchored spans. Flow-driven type
  promotion — pattern-promotion arms, promotion joins across assignments,
  and written-argument tracking — backs the flow families' spans.
- **Lint rules** — a 276-rule registry wired into the analyze face: all 89
  `package:lints` rules (34 core + 55 recommended), the opt-in
  diagnostic-mirror rule (an analyzer diagnostic outside `package:lints`),
  the 14 removed-registry no-ops the SDK still registers (named
  rules that resolve but never fire), and 172 further SDK rules outside the
  `package:lints` sets; enable sets resolve from `analysis_options.yaml`
  include chains.
- **pub/package layer** — consumers for pub's resolution artifacts
  (`package_config.json`, `pubspec.yaml`, `pubspec.lock`), workspace
  discovery, freshness advisories, and validation faces; no version solving.
- **Symbol index** — reference, inheritance (clause-typed supertype edges),
  and test graphs backing the query and impact faces.
- **Plugin system** — protocol v1 (frames, codec, handshake, manifest), the
  enforced runtime with discovery, spawn, isolation budgets, and idle
  eviction of quiescent hosts (an eviction releases the child's resident
  set and relaunches budget-free at the next interaction — a host memory
  action, never a crash), an `analysis_server_plugin` compatibility shim,
  and the host-side Dart package.
- **Plugin discovery** — `plugins:` declarations resolve through pub's
  package config (pub-native roots) in addition to `dartq_plugin.json`
  manifests and the naming convention; unresolved or unusable roots
  surface as structured issues instead of being skipped silently.
- **Persistence** — content-addressed per-file facts snapshots with atomic
  generation save/load (daemon debounced flush), and the persistent L3
  content store backing incremental re-analysis across sessions.
- **Workspace configuration** — optional `dartq.yaml` (named SDK contexts,
  generated-file policy, memory and cache limits), all-optional; unknown
  keys are ignored (only the `version` key and context labels are
  validated).
- **Frozen v1 output schemas** — versioned machine-readable JSON contracts
  (check/analyze/assists/query/index/impact/compat/explain domains) with CI
  validators and verbosity tiers.
- **Differential-testing harness and gate chain** — oracle vs dartq over
  shared corpora with `(code, file)` Jaccard comparison, auto-bisect,
  replay/edit-replay drivers, benchmark arms, corpus tooling, and per-gate
  scripts. The oracle of record is `dart analyze` from a pinned Dart
  3.13.1 install, and every differential gate holds the full-parity bar
  (Jaccard 1.0): the M0 syntax run (check face over the 255-code syntax
  universe), the M0 union run (analyze face over the 290-code union), the
  M1 frozen-code semantic run, the INFO-tier lint gate over the frozen
  lint-code universe (adjudicated exclusions in a rule-level divergence
  ledger), the M2
  warning-tier and M3 unused-family gates, the semantic wave-2 gate (the
  ERROR-tier continuation of the m1/m2 tiers over its frozen code
  universe), the valid-syntax acceptance gate (zero diagnostics over the
  feature-family corpus), the incremental-consistency gate (every step of
  each curated edit sequence replayed through a live daemon session must
  match a fresh full recompute byte-for-byte), and the reproducibility
  gate sealing a byte-identical output digest with a repro tuple. The
  serial verification window (`scripts/serial-gates.sh`) orchestrates the
  authoritative gate chain — differential gates, per-crate suites,
  daemon/plugin live faces, reproducibility, coverage — in one fixed
  order, and the per-crate CI gate (`scripts/ci.sh`) runs a hard doc gate
  (rustdoc per member with `--no-deps` under `RUSTDOCFLAGS=-D warnings`).
- **Packaging** — dual-license (Apache-2.0 OR MIT) publishable crates,
  crates.io metadata, CI workflow, and a committed `Cargo.lock`.

### Changed

- Performance passes across the frontend: scanner memchr skip fast paths
  and cheap recovery-option snapshots, parser/resolution hot-path hashing
  on `FxHashMap`, and batched workspace reads in the engine.
- Engine incremental recompute: the merged diagnostic output is cached
  against the contributors' change generations — a cycle where no
  contributor re-analyzed serves the standing vector instead of re-walking
  the merge, and a partial recompute splices only the changed
  contributors' runs.
- Structure-fingerprint gate: per-file blake3 digests over the structural
  face gate the O(workspace) resolution-graph rebuild — a body edit that
  leaves the file's API signature stable skips the rebuild with zero
  work.
- Parallel recompute: dirty-library re-analysis and per-file facts
  interning run on rayon's work-stealing pool (batch fan-out).
- Import-cycle handling: iterative Tarjan SCC condensation with cycle
  fingerprints; recompute follows condensation order and closure products
  are reused across cycles by fingerprint.
- Language-version handling: version-derived feature enablement clamps to
  the newest known language version (features shipped at or below it stay
  on; nothing past it switches on — the official posture, made explicit),
  and a `// @dart` override above the latest known version is diagnosed
  and dropped rather than silently accepted.
- Daemon budgets: a session-wide 256 MiB total cap joins the per-agent
  overlay caps, overlay commits write with `O_NOFOLLOW`, and panics
  render as one unified line.
- Daemon robustness: off-loop fix dispatch, per-group panic containment,
  bounded plugin teardown, and clamped untrusted plugin diagnostics.
- Hot-path panic posture: an inventory of panic primitives across the
  engine hot crates (engine, semantic, parser, scanner, and the lint
  bridge) found zero P0 sites reachable from arbitrary user input, and the
  cross-component pairing drifts it catalogued degrade structurally where
  they were converted: the lint bridge's 29-site parser-event pairing
  family falls back to in-position anchors, the scanner's diagnostic walk
  clamps to the source end, import-cycle salvage incoherence bails to a
  full recompute, static code-table drift degrades to the raw official
  name (exhaustiveness enforced by a sync test instead of a runtime
  panic), mutex poisoning is tolerated on engine read/apply paths, and
  const-eval wildcard arms return non-const verdicts. A drifted invariant
  costs a degraded span, row, or unit — never a crash on a
  user-reachable path.
- Content store: source bytes are stored deduplicated and served
  mmap-backed — cold loads copy nothing and standing memory moves to the
  page cache, so cold analysis starts faster at a lower resident
  footprint.
- Lint parity closures: additional SDK rules across the flow, const,
  Flutter, and format families join the registry, closing more of the
  oracle's firing set.
- Plugin crash rows (`dartq/plugin_crashed`) route only through
  `publishDiagnostics` pushes — one-shot, anchored, never repeated;
  `dartq/analyze` pull answers no longer carry them.

### Fixed

- Dead-code region anchoring: labeled-statement rows anchor at the first
  label token and for-header regions at the first unreachable node.
- Parser recovery alignment: extraneous-modifier faces, synthetic-formals
  reset, parameter-group recovery staying in-list, bracket-mismatch spill
  draining, and constructor-invocation recovery.
- Lint gating: `no_duplicate_case_values` keyed on the patterns version
  face, rule names resolved case-insensitively.
- pub validation: git URL/path shape checks, `tag_pattern` marker rules,
  fail-closed escapes, and the stale-config advisory face.

### Performance

Measured numbers only, faces labeled where applicable, from the recorded
round-1 evidence base; the dedicated dartq-vs-oracle wall-clock rerun and
further analyze-face numbers land with the 1.0.0 release gate chain — final
numbers re-verified at release:

- 100k-tier generated corpus (99,598 files, ~5.4M LOC), cold full
  analysis: dartq ≈6.7 s vs the oracle's single-round 632.9 s (≈95x);
  peak RSS 616 MB vs the oracle's ~4.17 GB (616,112 KiB total, 14,567 KiB
  per 100k LOC, analyze face).
- 10k-tier corpus (9,898 files), cold analysis: dartq ≈1.05 s (≈32x the
  oracle's cold run).
- Small corpus, the m0 differential corpus as measured (279 files,
  25,275 LOC): incremental edit latency over a 240-step manifest with
  resident in-memory overlays — resident p50 3.5 ms / p95 6.08 ms /
  p99 10.7 ms, vs a 57.8 ms warm-engine full-pass baseline and a 600 ms
  oracle hot median (p95 ≈ 98.7x the oracle rerun).
- Check face, clean corpus: dartq emits 0 bytes of machine output vs
  the oracle's 435,207 bytes (savings ratio 1.0, by design for the
  scan+parse-only face).
- Scanner micro-benchmark: 245 MB/s single-thread tokenization.

### Known limitations

- Semantics are pinned to the Dart 3.13.1 oracle: syntax features that
  newer SDKs ship behind experiment flags are diagnosed, never silently
  accepted.
- The daemon serves dartq's own JSON-RPC face (the `dartq/*` methods,
  `dartq/sync` edit reports, `dartq/diagnostics` pushes, `dartq/cancel`);
  it is not a language server and speaks no LSP — no `textDocument/*` or
  lifecycle frames exist. The 1.0.0 differential gates cover the `check`
  and `analyze` faces.

[1.0.0]: https://github.com/fluttercandies/dartq/releases/tag/v1.0.0
