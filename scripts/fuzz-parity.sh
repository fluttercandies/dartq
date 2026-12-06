#!/usr/bin/env bash
# fuzz-parity.sh — differential parity of `dartq analyze` / `dartq test`
# against the official tools under seeded random edit sequences.
#
# Each step edits the corpus (concrete file operations), asks dartq right
# away — no waiting for file-system events — then the oracle on the same
# tree with the same SDK, and compares:
#   analyze  dartq analyze --format json  vs  dart analyze --format=json
#            (severity, code, file, line, column, message) rows + exit code
#   test     dartq test [--flutter] vs dart test -r json / flutter test
#            --machine: (outcome, suite, name) rows + exit code; the
#            --stats=verbose verdicts (cached / grouped / stock) are tallied
#            so the summary shows the replay, guard and grouped paths ran
# Rows are deduplicated sets. Oracle answers are cached by the tree's
# content hash (target/fuzz-parity/oracle-cache), so a state seen before
# never runs the oracle twice.
#
# analyze steps draw from: function-body edits, public API changes
# (signature, rename, added/removed members and declarations), syntax
# errors made and fixed, added/deleted/renamed files (importers following
# or not), part/part-of pairs, import churn, analysis_options edits (lint
# toggles, analyzer.errors mappings, excludes, include, plugin diagnostic
# levels), pubspec edits (dependencies, resolution) with or without
# `pub get` (package_config), plugin rule source edits, edits to the file
# the plugin reads (listed.txt), mixed multi-file rounds, file reverts,
# plain reruns and resident kills (a successor serving from the caches),
# and in-place edits of what no edit of the tree announces: a package in
# a pub cache and a path dependency outside the copy (a scratch copy's
# governing pubspec depends on both; `--in-place` runs leave them out).
# --cold P stops the residents after a step's edits with probability P,
# so the ask finds no daemon: dartq runs with the library cache on and
# answer records off, and `checkout` steps write the tree back to an
# earlier cold step's state (a branch switch and back).
# test steps: added/renamed/red/skipped/grouped tests, library and helper
# edits, fixture files a test reads, added/deleted suites, compile errors,
# reverts, reruns; whole-directory and single-suite aims.
#
# A divergence stops the seed, is shrunk to a short reproduction (fresh
# scratch copy and dartq state per trial) and saved as a scenario file;
# the printed command replays it.
#
# Usage:
#   scripts/fuzz-parity.sh [--face analyze|test] [--corpus DIR] [--target REL]
#                          [--steps N] [--seed S]... [--ops k1,k2] [--in-place]
#                          [--cold P] [--library-cache]
#   scripts/fuzz-parity.sh --face analyze --scenario target/evidence/.../repro.json
#
# Defaults: --face analyze over tests/fuzz/workspace (a pub workspace with
# three members whose options include the root's, a path analyzer plugin
# and a plugin input file); --face test over tests/testface/dart_pkg
# (tests/testface/flutter_pkg for flutter_test). An external corpus is any
# pub workspace or package: give --corpus (and --target for one member),
# and --in-place to edit it where it stands — every touched file, pub's
# resolution files included, is restored at exit (`git status` stays
# clean). The SDK is --sdk, else $DART_SDK, else the fvm default's; dartq
# is ./target/release/dartq (cargo build --release -p dartq-cli).
#
# Plugin hosts: --plugin-hosts DIR shares one plugin-host cache across the
# invocation's runs. A cold host build can outlast a run, and a run's end
# stops a build still going, so such an invocation first builds the host in
# a session that waits for it (--warm-timeout; --warm-plugin-hosts does
# only that and exits, for a CI step with its own clock).
#
# Isolation: every run (and every shrink trial) gets a private state root
# — XDG_CACHE_HOME, DARTQ_CACHE_DIR and a copy of the dartq binary under
# it — so the resident servers it starts are told apart by path and
# stopped at exit; the user's caches and ~/.dartq are never written.
# Evidence: target/evidence/fuzz-parity/<face>/seed<S>/ (scenario.json,
# results.json, repro.json on a divergence) and summary.json.
# Exit codes: 0 parity held on every seed; 1 a seed diverged; 2 usage or
# environment.

set -u -o pipefail
cd "$(dirname "$0")/.." || exit 2
case "${1:-}" in
-h | --help)
  sed -n '2,/^set -u -o pipefail/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
  exit 0
  ;;
esac
command -v python3 >/dev/null 2>&1 || { echo "fuzz-parity: python3 is required" >&2; exit 2; }
python3 scripts/lib/fuzz_parity.py "$@"
rc=$?
[ "$rc" -le 1 ] || rc=2
exit "$rc"
