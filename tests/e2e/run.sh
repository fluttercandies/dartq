#!/usr/bin/env bash
# run.sh — the dartq process-level e2e suite (#2586): every CLI verb
# under complex real-world situations, against the real release binary
# over real package trees.
#
# Usage:
#   cargo build --release -p dartq-cli
#   tests/e2e/run.sh
#
# Prerequisites: bash, python3, git (the worktree legs). The real Dart
# SDK (default the fvm default, override with DARTQ_DART_SDK) is needed
# only by the dart-toolchain legs (the test-run handle, the SDK-symbol
# rename refusal, the pub-get cross-situation); without it those legs
# report SKIP and the rest of the suite still runs. Evidence lands under
# target/evidence/e2e/ (per-leg stdout/stderr/rc plus this run's legs
# table); the scratch trees and the isolated session registry are removed
# at exit and every spawned process is torn down (the zero-orphan rule).
#
# Serial-phase tool: one dartq process per leg (plus its resident session
# where the leg tests one), no cargo, no oracle.

# No `set -e`: legs collect failures through the harness and keep going.
set -uo pipefail

cd "$(dirname "$0")"
source lib/common.sh

mkdir -p "$EVIDENCE"

if [ ! -x "$DARTQ" ]; then
  echo "e2e: dartq binary not found at $DARTQ (cargo build --release -p dartq-cli)" >&2
  exit 2
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo "e2e: python3 is required" >&2
  exit 2
fi
if ! command -v git >/dev/null 2>&1; then
  echo "e2e: git is required (the worktree legs)" >&2
  exit 2
fi

echo "dartq e2e suite — binary $DARTQ"
echo "scratch root $E2E_WORK (isolated caches), evidence $EVIDENCE"
echo

# Each leg family sources in and runs; leg_begin/ok/bad above print the
# live verdict stream and the trap aggregates at exit. Leg selection: the
# optional arguments name the legs to run (`run.sh 11` = the CI golden
# leg alone, scripts/ci.sh's e2e step); the default runs the whole suite.
source legs/01-packages.sh
source legs/02-session.sh
source legs/03-events.sh
source legs/04-resolve-complete.sh
source legs/05-compat.sh
source legs/06-fix-rename.sh
source legs/07-mcp.sh
source legs/08-cross.sh
source legs/09-exit-codes.sh
source legs/10-debug.sh
source legs/11-routed-parity.sh
source legs/12-plugin-sidecar.sh
source legs/13-orphans.sh
source legs/14-gate.sh
source legs/15-tree-history.sh
source legs/16-pinned-inputs.sh
source legs/17-test-faces.sh
source legs/18-unseen-inputs.sh
source legs/19-early-answer.sh
source legs/20-pool-join.sh
source legs/21-derived-load.sh
source legs/22-plugin-targets.sh

ALL_LEGS="01 02 03 04 05 06 07 08 09 10 11 12 13 14 15 16 17 18 19 20 21 22"
for leg in ${*:-$ALL_LEGS}; do
  case $leg in
    01) legs_01_run ;;
    02) legs_02_run ;;
    03) legs_03_run ;;
    04) legs_04_run ;;
    05) legs_05_run ;;
    06) legs_06_run ;;
    07) legs_07_run ;;
    08) legs_08_run ;;
    09) legs_09_run ;;
    10) legs_10_run ;;
    11) legs_11_run ;;
    12) legs_12_run ;;
    13) legs_13_run ;;
    14) legs_14_run ;;
    15) legs_15_run ;;
    16) legs_16_run ;;
    17) legs_17_run ;;
    18) legs_18_run ;;
    19) legs_19_run ;;
    20) legs_20_run ;;
    21) legs_21_run ;;
    22) legs_22_run ;;
    *)
      echo "e2e: unknown leg '$leg' (expected one of: $ALL_LEGS)" >&2
      exit 2
      ;;
  esac
done

# Zero-orphan gate: nothing the suite spawned may outlive it — any live
# dartq process whose command line OR working directory belongs to this
# run's scratch root fails the leg. Never the user's own dartq sessions
# or MCP hosts (they live elsewhere). The cleanup trap (which runs
# session stop --all under the isolated registry) fires after this
# check, so a leak here fails the suite while the trap still sweeps.
leg_begin zero-orphans "no dartq/dart/flutter process outlives the suite"
"$DARTQ" session stop --all >/dev/null 2>&1 || true
sleep 0.3
# The table is read before the filter runs: a pipeline's processes start
# together, so a `ps` piped into the filter may list the filter itself,
# whose program text holds the scratch root and the word dartq.
procs="$(ps -axo pid=,command=)"
orphans="$(printf '%s\n' "$procs" | grep -E '[d]artq' | awk -v work="$E2E_WORK" '
  $0 ~ work { print; next }
  {
    # A child spawned with cwd inside the scratch root (e.g. a dartq
    # test runner) carries the root in its cwd, not its command line.
    pid = $1
    cmd = "lsof -a -p " pid " -d cwd -Fn 2>/dev/null"
    while ((cmd | getline line) > 0)
      if (index(line, work) == 2) { print; break }
    close(cmd)
  }')"
if [ -n "$orphans" ]; then
  bad "no spawned process survives" "$orphans"
else
  ok "no spawned process survives (scoped to $E2E_WORK)"
fi

printf '\n suite complete — see target/evidence/e2e/\n'
