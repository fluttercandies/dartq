#!/usr/bin/env bash
# ide-parity.sh — end-to-end parity of the IDE-reuse route.
#
# Plants a VS Code and a JetBrains configuration under a throwaway HOME,
# runs `dartq ide enable`, and drives each editor's entry the way the
# editor does (tests/ide/ide_parity.py stands in for both), walks a
# fixed scenario of disk edits and editor actions, and after every step
# holds `dartq analyze --format=json` (the route switched on by enable's
# `ide.enabled`) to the oracle
# `dart analyze --format=json`: same diagnostics, same exit code, and the
# IDE route taken exactly where the scenario says it may be.
#
# Everything runs under a throwaway HOME and XDG_CACHE_HOME inside the work
# dir, so the editor configs, the proxy registry, the code table and the
# residents never touch the invoking user's (the pub cache is shared,
# read-only). Light: one small fixture, one analysis server.
#
# Usage: scripts/ide-parity.sh [vscode|jetbrains|both] [dartq-binary] [dart-binary]
#   defaults: both, target/release/dartq, `dart` on PATH.
#   IDE_PARITY_EXPECT=route|fallback|auto (default auto): whether the SDK
#   line must take the IDE route, must fall back at the version gate, or
#   whichever the first route step shows (per editor).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
EDITOR_KIND="${1:-both}"
DARTQ="${2:-$REPO_ROOT/target/release/dartq}"
DART="${3:-$(command -v dart)}"
# /tmp, not $TMPDIR: macOS caps a unix socket path at 104 bytes, and the
# per-user $TMPDIR alone eats most of that.
WORK="$(mktemp -d /tmp/dqide.XXXXXX)"
trap 'rm -rf "$WORK"' EXIT

python3 "$REPO_ROOT/tests/ide/ide_parity.py" "$DARTQ" "$DART" "$WORK" "$EDITOR_KIND"
