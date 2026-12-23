# legs/18-unseen-inputs.sh — what the analyzer reads that no event
# announces, under one live resident daemon: a `flutter.assets` file and
# a `path` dependency's folder that vanish and come back, the missing
# asset's folder closed and opened again (pubspec
# validation checks them for existence), the target of a link to a file
# edited outside the tree, a file with a second hard link outside the
# tree (made before the daemon started, or while it runs) written in
# place through that name, a dangling link to a folder whose target
# appears with a Dart file, and an options include reached through a
# link to a folder, edited inside the tree and outside it. Then, with no
# daemon up, an answered-turn record and the library cache that hit over
# the unchanged tree miss once an asset vanishes. Each run reports the
# rows and the exit tier `dart analyze` reports over the same tree.
#
# Needs a Unix host and the real Dart SDK (DARTQ_DART_SDK); otherwise
# SKIP.

# unseen_check ID DESCRIPTION — one run against the oracle, answered by
# the daemon the last run left up.
unseen_check() {
  local id="$1" what="$2"
  run_dartq_in "r18-$id" "$UNSEEN_APP" analyze --format json . >/dev/null
  local rc=$DQ_RC
  ( cd "$UNSEEN_APP" && "$DARTQ_DART_SDK/bin/dart" analyze --format=json . ) \
    >"$EVIDENCE/r18-$id-oracle.out" 2>/dev/null
  local oracle_rc=$?
  assert_eq "$rc" "$oracle_rc" "$what: the exit tier matches dart analyze"
  if [ "$(history_rows "$EVIDENCE/r18-$id.out")" = "$(history_rows "$EVIDENCE/r18-$id-oracle.out")" ]; then
    ok "$what: the rows match dart analyze"
  else
    bad "$what: the rows match dart analyze" \
      "$(diff <(history_rows "$EVIDENCE/r18-$id.out") <(history_rows "$EVIDENCE/r18-$id-oracle.out") | head -5)"
  fi
}

# unseen_cold ID DESCRIPTION — unseen_check with no daemon up, waiting
# for what the run saves after its reply.
unseen_cold() {
  history_stop
  history_clear
  unseen_check "$1" "$2"
  pinned_wait_saved || true
}

# unseen_code ID TEXT — the oracle's output of run ID holds TEXT (a code
# or a file): the step changed what `dart analyze` reports, so a stale
# answer cannot pass.
unseen_code() {
  if grep -qF -- "$2" "$EVIDENCE/r18-$1-oracle.out"; then
    ok "$1: dart analyze reports $2"
  else
    bad "$1: dart analyze reports $2" "$(head -c 300 "$EVIDENCE/r18-$1-oracle.out")"
  fi
}

legs_18_run() {
  leg_begin unseen-inputs "inputs no event announces reach a live daemon's answers"
  if [ ! -x "$DARTQ_DART_SDK/bin/dart" ]; then
    skip "no Dart SDK at $DARTQ_DART_SDK"
    return
  fi
  local work="$E2E_WORK/unseen"
  rm -rf "$work"
  UNSEEN_APP="$work/repo/app"
  make_pkg "$UNSEEN_APP" app
  make_pkg "$work/repo/dep" dep
  wf "$UNSEEN_APP/pubspec.yaml" "name: app
environment:
  sdk: ^3.5.0
dev_dependencies:
  dep:
    path: ../dep
flutter:
  assets:
    - assets/a.png
"
  wf "$UNSEEN_APP/assets/a.png" "png"
  wf "$UNSEEN_APP/cfg_real/lints.yaml" "linter:
  rules:
    - avoid_print
"
  ln -s cfg_real "$UNSEEN_APP/shared"
  wf "$UNSEEN_APP/analysis_options.yaml" "include: shared/lints.yaml
"
  wf "$UNSEEN_APP/lib/p.dart" "void p() => print('p');
"
  wf "$work/outside/o.dart" "int o = 1;
"
  ln -s "$work/outside/o.dart" "$UNSEEN_APP/lib/olink.dart"
  wf "$UNSEEN_APP/lib/h.dart" "int h = 1;
"
  ln "$UNSEEN_APP/lib/h.dart" "$work/outside/h.dart"
  ln -s ../../later_dir "$UNSEEN_APP/lib/later"
  export DARTQ_DART="$DARTQ_DART_SDK/bin/dart" DARTQ_IDE=0
  history_stop

  unseen_check seed "the first run"
  rm "$UNSEEN_APP/assets/a.png"
  unseen_check asset-gone "an asset deleted"
  unseen_code asset-gone asset_does_not_exist
  # The missing asset's folder closed (only its ctime moves): the
  # validator's stat below it throws and the pubspec loses its
  # diagnostics. Searchable again but not listable, the asset reads as
  # absent once more; then open.
  chmod 000 "$UNSEEN_APP/assets"
  unseen_check asset-closed "an absent asset's folder closed"
  if grep -qF asset_does_not_exist "$EVIDENCE/r18-asset-closed-oracle.out"; then
    bad "asset-closed: dart analyze drops the pubspec's rows" \
      "$(head -c 300 "$EVIDENCE/r18-asset-closed-oracle.out")"
  else
    ok "asset-closed: dart analyze drops the pubspec's rows"
  fi
  chmod 100 "$UNSEEN_APP/assets"
  unseen_check asset-searchable "the folder searchable, not listable"
  unseen_code asset-searchable asset_does_not_exist
  chmod 755 "$UNSEEN_APP/assets"
  wf "$UNSEEN_APP/assets/a.png" "png"
  unseen_check asset-back "the asset back"
  mv "$work/repo/dep" "$work/repo/dep.moved"
  unseen_check dep-gone "a path dependency's folder gone"
  unseen_code dep-gone path_does_not_exist
  mv "$work/repo/dep.moved" "$work/repo/dep"
  unseen_check dep-back "the path dependency back"
  wf "$work/outside/o.dart" "int o = 'bad';
"
  unseen_check file-link "a linked file's target outside the tree edited"
  unseen_code file-link invalid_assignment
  wf "$work/outside/h.dart" "int h = 'bad';
"
  unseen_check hard-link "a hard-linked file written through its name outside the tree"
  unseen_code hard-link lib/h.dart
  # A hard link made while the daemon runs, to a file that had one name.
  wf "$UNSEEN_APP/lib/k.dart" "int k = 1;
"
  unseen_check late-link-seed "a file with one name"
  ln "$UNSEEN_APP/lib/k.dart" "$work/outside/k.dart"
  unseen_check late-link "a hard link to it made outside the tree"
  wf "$work/outside/k.dart" "int k = 'bad';
"
  unseen_check late-link-write "the file written through the later link"
  unseen_code late-link-write lib/k.dart
  mkdir -p "$work/repo/later_dir"
  wf "$work/repo/later_dir/x.dart" "int later = 'bad';
"
  unseen_check dangling "a dangling link's target created with a Dart file"
  unseen_code dangling lib/later/x.dart
  wf "$work/repo/later_dir/y.dart" "int later2 = 'bad';
"
  unseen_check through-link "a Dart file added through the resolved link"
  unseen_code through-link lib/later/y.dart
  wf "$UNSEEN_APP/cfg_real/lints.yaml" "linter:
  rules:
    - avoid_print
    - prefer_double_quotes
"
  unseen_check include-in "a linked include edited inside the tree"
  unseen_code include-in prefer_double_quotes
  wf "$work/outside_cfg/lints.yaml" "linter:
  rules:
    - avoid_print
"
  rm "$UNSEEN_APP/shared"
  ln -s "$work/outside_cfg" "$UNSEEN_APP/shared"
  unseen_check include-retarget "the include's link retargeted outside the tree"
  wf "$work/outside_cfg/lints.yaml" "linter:
  rules:
    - avoid_print
    - prefer_double_quotes
"
  unseen_check include-out "a linked include edited outside the tree"
  unseen_code include-out prefer_double_quotes

  # With no daemon up: an answered-turn record, then the library cache,
  # seeded over the tree as it stands, must miss once an asset vanishes.
  # Files below a followed folder link are never cached: the link goes.
  rm "$UNSEEN_APP/lib/later"
  local cache
  for cache in record library; do
    local hit
    if [ "$cache" = record ]; then
      export DARTQ_LIBRARY_CACHE=0 DARTQ_ANSWER_RECORD=1
      hit='answer record hit'
    else
      export DARTQ_LIBRARY_CACHE=1 DARTQ_ANSWER_RECORD=0
      hit='library cache hit'
    fi
    unseen_cold "$cache-seed" "a $cache's first run"
    unseen_cold "$cache-same" "a $cache over an unchanged tree"
    pinned_served "$cache-same" "a $cache over an unchanged tree" "$hit"
    rm "$UNSEEN_APP/assets/a.png"
    unseen_cold "$cache-asset-gone" "a $cache after an asset was deleted"
    unseen_code "$cache-asset-gone" asset_does_not_exist
    pinned_served "$cache-asset-gone" "a $cache after an asset was deleted" -
    wf "$UNSEEN_APP/assets/a.png" "png"
  done
  history_stop
  unset DARTQ_DART DARTQ_IDE DARTQ_LIBRARY_CACHE DARTQ_ANSWER_RECORD
}
