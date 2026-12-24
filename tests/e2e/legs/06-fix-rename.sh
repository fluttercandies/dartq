# legs/06-fix-rename.sh — the writing verbs: `dartq fix` (apply is the
# default) rewrites files in place and records every row's outcome; an
# anchor a concurrent edit erases is refused as `stale` and the on-disk
# edit survives untouched; `dartq rename --write` applies its edit set and
# refuses anything outside the workspace.
#
# fix takes no --sdk flag (its engine comes from $DART_SDK), so this leg
# exports the stub SDK for its duration.

# unnecessary_new_rows DIR ID — the UNNECESSARY_NEW row count `dart
# analyze` (the real SDK, DARTQ_DART_SDK) reports over DIR.
unnecessary_new_rows() {
  ( cd "$1" && "$DARTQ_DART_SDK/bin/dart" analyze --format=machine . ) \
    >"$EVIDENCE/$2.out" 2>&1
  grep -c 'UNNECESSARY_NEW' "$EVIDENCE/$2.out"
}

# oracle_rows DIR ID — the row count `dart analyze` (the real SDK,
# DARTQ_DART_SDK) reports over DIR.
oracle_rows() {
  ( cd "$1" && "$DARTQ_DART_SDK/bin/dart" analyze --format=machine . ) \
    >"$EVIDENCE/$2.out" 2>&1
  grep -c '|' "$EVIDENCE/$2.out"
}

# line_break_faults FILE... — the bare LFs and lone CRs the files hold.
line_break_faults() {
  python3 - "$@" <<'PY'
import sys
faults = 0
for path in sys.argv[1:]:
    data = open(path, 'rb').read().replace(b'\r\n', b'')
    faults += data.count(b'\n') + data.count(b'\r')
print(faults)
PY
}

legs_06_run() {
  local base="$E2E_WORK/write"
  mkdir -p "$base"
  make_stub_sdk "$base/sdk"
  export DART_SDK="$base/sdk"

  # --- fix --apply: the clean apply ------------------------------------
  # One unused_import diagnostic materializes three candidates (no
  # analysis_options.yaml in the fixture, so the suppress row never
  # mints): the import deletion (primary), a line ignore comment, and a
  # file ignore comment. The dry run lists every candidate with its
  # `role` key; the apply writes only the primary one — one candidate per
  # diagnostic, the ignore comments never auto-applied.
  leg_begin fix-apply "fix applies the unused-import removal and re-analyzes clean"
  make_pkg "$base/fx" "fx"
  wf "$base/fx/lib/helper.dart" 'int helper() => 1;
'
  wf "$base/fx/lib/main.dart" "import 'helper.dart';

int main() => 2;
"
  run_dartq_in fix-dry "$base/fx" fix --dry-run lib
  assert_eq "$DQ_RC" 0 "the dry run proposes without writing"
  assert_contains "$(cat "$(out_file fix-dry)")" 'edits:[' \
    "the lon document carries the edit set"
  assert_contains "$(cat "$(out_file fix-dry)")" 'role:primary' \
    "every proposal row carries its role key"
  assert_contains "$(cat "$(out_file fix-dry)")" 'role:ignore_line' \
    "the ignore-comment candidates are listed beside the primary one"
  assert_contains "$(cat "$(out_file fix-dry)")" 'role:ignore_file' \
    "the file-level ignore candidate is listed too"
  assert_contains "$(cat "$base/fx/lib/main.dart")" "import 'helper.dart';" \
    "the dry run left the file untouched"
  # The same file spelled from its own folder and from a sibling one:
  # the same edit set, each in the caller's spelling (a bare name used to
  # lose the workspace and every semantic row).
  mkdir -p "$base/fx/tool"
  local main_set spelled
  main_set="$(grep '^{file:lib/main.dart ' "$(out_file fix-dry)" | sed 's/^{file:[^ ]* //')"
  for spelled in "lib|main.dart" "lib|./main.dart" "tool|../lib/main.dart"; do
    run_dartq_in "fix-dry-${spelled%%|*}" "$base/fx/${spelled%%|*}" fix --dry-run "${spelled#*|}"
    if [ -n "$main_set" ] &&
      [ "$(grep "^{file:${spelled#*|} " "$(out_file "fix-dry-${spelled%%|*}")" | sed 's/^{file:[^ ]* //')" = "$main_set" ]; then
      ok "fix ${spelled#*|} from $(basename "${spelled%%|*}"): the edit set of lib/main.dart"
    else
      bad "fix ${spelled#*|} from $(basename "${spelled%%|*}"): the edit set of lib/main.dart" \
        "$(head -c 300 "$(out_file "fix-dry-${spelled%%|*}")") $(err_of "fix-dry-${spelled%%|*}" | head -2)"
    fi
  done

  run_dartq_in fix-apply "$base/fx" fix lib
  assert_eq "$DQ_RC" 0 "the apply run exits clean"
  assert_contains "$(cat "$base/fx/lib/main.dart")" "int main() => 2;" \
    "the file was rewritten in place"
  assert_not_contains "$(cat "$base/fx/lib/main.dart")" "import 'helper.dart';" \
    "the unused import is gone"
  assert_not_contains "$(cat "$base/fx/lib/main.dart")" "ignore" \
    "the ignore-comment candidates were not auto-applied"
  assert_contains "$(cat "$(out_file fix-apply)")" 'role:primary' \
    "the apply record carries only the primary rows"
  assert_not_contains "$(cat "$(out_file fix-apply)")" 'ignore_line' \
    "rows the role selection filtered out are omitted from the record"
  run_dartq_in fix-recheck "$base/fx" analyze --engine lib
  assert_eq "$DQ_RC" 0 "the post-fix tree analyzes clean"

  # --- fix --role: the explicit suppression selection -------------------
  # The opt-in face: `--role ignore_line` applies only the ignore-comment
  # candidates; the code change (and the file-level comment) never lands.
  leg_begin fix-role "fix --role ignore_line writes only the ignore comment"
  wf "$base/fx/lib/main.dart" "import 'helper.dart';

int main() => 2;
"
  run_dartq_in fix-role "$base/fx" fix --role ignore_line lib
  assert_eq "$DQ_RC" 0 "the role-selected apply exits clean"
  assert_contains "$(cat "$base/fx/lib/main.dart")" "import 'helper.dart';" \
    "the code-change candidate was not applied"
  assert_contains "$(cat "$base/fx/lib/main.dart")" "// ignore: unused_import" \
    "only the line ignore comment was written"
  assert_not_contains "$(cat "$base/fx/lib/main.dart")" "ignore_for_file" \
    "the file-level candidate stayed a proposal"

  # --- fix: the ignore offers dedup per file -----------------------------
  # Two files reporting the same code on the same line each get their own
  # line and file ignore rows; a line reporting the code twice still gets
  # one of each. Each role's apply writes the comments into both files,
  # and `dart analyze` then reports the code nowhere.
  leg_begin fix-ignore-per-file "fix offers and applies ignore comments per file"
  make_pkg "$base/ig" "ig"
  wf "$base/ig/analysis_options.yaml" 'linter:
  rules:
    - unnecessary_new
'
  local ig_a="class A {}
var a = new A();
" ig_b="class B {}
var b = new B(), c = new B();
"
  wf "$base/ig/lib/a.dart" "$ig_a"
  wf "$base/ig/lib/b.dart" "$ig_b"
  run_dartq_in fix-ig-dry "$base/ig" fix --dry-run lib
  assert_eq "$DQ_RC" 0 "the dry run proposes without writing"
  local ig_file
  for ig_file in a.dart b.dart; do
    assert_eq "$(grep "$ig_file" "$(out_file fix-ig-dry)" | grep -o 'role:ignore_line' | wc -l | tr -d ' ')" 1 \
      "$ig_file gets exactly one line ignore row"
    assert_eq "$(grep "$ig_file" "$(out_file fix-ig-dry)" | grep -o 'role:ignore_file' | wc -l | tr -d ' ')" 1 \
      "$ig_file gets exactly one file ignore row"
  done
  if [ -x "$DARTQ_DART_SDK/bin/dart" ]; then
    assert_eq "$(unnecessary_new_rows "$base/ig" fix-ig-oracle-before)" 3 \
      "dart analyze reports the three rows first"
  fi
  run_dartq_in fix-ig-line "$base/ig" fix --role ignore_line lib
  assert_eq "$DQ_RC" 0 "the ignore_line apply exits clean"
  assert_eq "$(grep -c 'summary:{applied:1 stale:0}' "$(out_file fix-ig-line)")" 2 \
    "the ignore_line apply writes one row into each file"
  assert_eq "$(cat "$base/ig/lib/a.dart")" "class A {}
// ignore: unnecessary_new
var a = new A();" "a.dart carries its line ignore comment"
  assert_eq "$(cat "$base/ig/lib/b.dart")" "class B {}
// ignore: unnecessary_new
var b = new B(), c = new B();" "b.dart carries one line ignore comment for its two reports"
  if [ -x "$DARTQ_DART_SDK/bin/dart" ]; then
    assert_eq "$(unnecessary_new_rows "$base/ig" fix-ig-oracle-line)" 0 \
      "dart analyze reports no unnecessary_new after the line ignores"
  else
    skip "no Dart SDK at $DARTQ_DART_SDK (the oracle recheck)"
  fi
  wf "$base/ig/lib/a.dart" "$ig_a"
  wf "$base/ig/lib/b.dart" "$ig_b"
  run_dartq_in fix-ig-file "$base/ig" fix --role ignore_file lib
  assert_eq "$DQ_RC" 0 "the ignore_file apply exits clean"
  assert_eq "$(grep -c 'summary:{applied:1 stale:0}' "$(out_file fix-ig-file)")" 2 \
    "the ignore_file apply writes one row into each file"
  assert_eq "$(cat "$base/ig/lib/a.dart")" "// ignore_for_file: unnecessary_new

class A {}
var a = new A();" "a.dart carries its file ignore comment"
  assert_eq "$(cat "$base/ig/lib/b.dart")" "// ignore_for_file: unnecessary_new

class B {}
var b = new B(), c = new B();" "b.dart carries its file ignore comment"
  if [ -x "$DARTQ_DART_SDK/bin/dart" ]; then
    assert_eq "$(unnecessary_new_rows "$base/ig" fix-ig-oracle-file)" 0 \
      "dart analyze reports no unnecessary_new after the file ignores"
  else
    skip "no Dart SDK at $DARTQ_DART_SDK (the oracle recheck)"
  fi

  # --- fix: one line's codes land in one comment --------------------------
  # Two codes on one line: the ignore_line apply writes one
  # `// ignore: a, b` (the analyzer reads only the comment right above
  # the line), spliced into an existing comment as one insertion; the
  # ignore_file apply one `// ignore_for_file: a, b`; the suppress apply
  # one `analyzer: errors:` section. A dry run naming the role prints the
  # rows the apply writes, and `dart analyze` reports nothing after each.
  leg_begin fix-ignore-fold "fix folds the codes of one spot into one comment"
  make_pkg "$base/fold" "fold"
  local fold_options='linter:
  rules:
    - unnecessary_new
    - avoid_init_to_null
' fold_src='class A {}
A? b = null; var a = new A();
  // ignore: unused_element
  A? c = null; var d = new A();
'
  wf "$base/fold/analysis_options.yaml" "$fold_options"
  wf "$base/fold/lib/a.dart" "$fold_src"
  if [ -x "$DARTQ_DART_SDK/bin/dart" ]; then
    assert_eq "$(oracle_rows "$base/fold" fix-fold-oracle-before)" 4 \
      "dart analyze reports the two codes of each line first"
  fi
  run_dartq_in fix-fold-dry "$base/fold" fix --dry-run --role ignore_line lib
  assert_eq "$DQ_RC" 0 "the role dry run proposes without writing"
  assert_eq "$(grep -o 'role:ignore_line' "$(out_file fix-fold-dry)" | wc -l | tr -d ' ')" 2 \
    "the role dry run prints one row per line"
  assert_contains "$(cat "$(out_file fix-fold-dry)")" 'text:"// ignore: avoid_init_to_null, unnecessary_new\n"' \
    "the new comment lists both codes"
  assert_contains "$(cat "$(out_file fix-fold-dry)")" 'text:" avoid_init_to_null, unnecessary_new,"' \
    "the splice into the existing comment lists both codes"
  run_dartq_in fix-fold-line "$base/fold" fix --role ignore_line lib
  assert_contains "$(cat "$(out_file fix-fold-line)")" 'summary:{applied:2 stale:0}' \
    "the apply writes the rows the dry run printed"
  assert_eq "$(cat "$base/fold/lib/a.dart")" "class A {}
// ignore: avoid_init_to_null, unnecessary_new
A? b = null; var a = new A();
  // ignore: avoid_init_to_null, unnecessary_new, unused_element
  A? c = null; var d = new A();" "one comment per line"
  if [ -x "$DARTQ_DART_SDK/bin/dart" ]; then
    assert_eq "$(oracle_rows "$base/fold" fix-fold-oracle-line)" 0 \
      "dart analyze reports nothing after the line comments"
  fi
  wf "$base/fold/lib/a.dart" "$fold_src"
  run_dartq_in fix-fold-file "$base/fold" fix --role ignore_file lib
  assert_contains "$(cat "$(out_file fix-fold-file)")" 'summary:{applied:1 stale:0}' \
    "the file codes land as one row"
  assert_contains "$(cat "$base/fold/lib/a.dart")" "// ignore_for_file: " \
    "the file comment is written"
  assert_eq "$(grep -c 'ignore_for_file' "$base/fold/lib/a.dart")" 1 "one file comment"
  if [ -x "$DARTQ_DART_SDK/bin/dart" ]; then
    assert_eq "$(oracle_rows "$base/fold" fix-fold-oracle-file)" 0 \
      "dart analyze reports nothing after the file comment"
  fi
  wf "$base/fold/lib/a.dart" "$fold_src"
  run_dartq_in fix-fold-suppress "$base/fold" fix --role suppress lib
  assert_contains "$(cat "$(out_file fix-fold-suppress)")" 'summary:{applied:1 stale:0}' \
    "the options codes land as one row"
  assert_eq "$(cat "$base/fold/analysis_options.yaml")" "linter:
  rules:
    - unnecessary_new
    - avoid_init_to_null
analyzer:
  errors:
    avoid_init_to_null: ignore
    unnecessary_new: ignore" "one analyzer section"
  if [ -x "$DARTQ_DART_SDK/bin/dart" ]; then
    assert_eq "$(oracle_rows "$base/fold" fix-fold-oracle-suppress)" 0 \
      "dart analyze reports nothing after the suppression"
  else
    skip "no Dart SDK at $DARTQ_DART_SDK (the oracle recheck)"
  fi

  # --- fix: a CRLF file keeps CRLF ------------------------------------------
  # Every line a fix inserts takes the file's line break at its spot:
  # the ignore comments, the file comment, the options section, and the
  # code changes leave no bare LF (nor a lone CR) in a CRLF file, and
  # `dart analyze` reports nothing after each.
  leg_begin fix-crlf "fix writes a CRLF file's new lines as CRLF"
  make_pkg "$base/crlf" "crlf"
  local cr=$'\r'
  local crlf_options="linter:$cr
  rules:$cr
    - unnecessary_new$cr
" crlf_src="import 'helper.dart';$cr
$cr
class A {}$cr
var a = new A();$cr
"
  wf "$base/crlf/lib/helper.dart" "int helper() => 1;$cr
"
  local crlf_role
  for crlf_role in ignore_line ignore_file suppress primary; do
    wf "$base/crlf/analysis_options.yaml" "$crlf_options"
    wf "$base/crlf/lib/main.dart" "$crlf_src"
    if [ "$crlf_role" = primary ]; then
      run_dartq_in "fix-crlf-$crlf_role" "$base/crlf" fix lib
    else
      run_dartq_in "fix-crlf-$crlf_role" "$base/crlf" fix --role "$crlf_role" lib
    fi
    assert_eq "$DQ_RC" 0 "the $crlf_role apply exits clean"
    assert_contains "$(cat "$(out_file "fix-crlf-$crlf_role")")" " stale:0}" \
      "the $crlf_role apply writes every row"
    assert_eq "$(line_break_faults "$base/crlf/lib/main.dart" "$base/crlf/analysis_options.yaml")" 0 \
      "the $crlf_role apply leaves no bare LF or lone CR"
    if [ "$crlf_role" = primary ]; then
      assert_not_contains "$(cat "$base/crlf/lib/main.dart")" "new A" \
        "the primary apply removed the keyword"
    fi
    if [ -x "$DARTQ_DART_SDK/bin/dart" ]; then
      assert_eq "$(oracle_rows "$base/crlf" "fix-crlf-oracle-$crlf_role")" 0 \
        "dart analyze reports nothing after the $crlf_role apply"
    fi
  done

  # --- a file that is not UTF-8 ------------------------------------------
  # `dart analyze` cannot read a UTF-16 file (nor any that is not UTF-8):
  # it reports nothing in it, and a URI naming it does not exist. The
  # engine face answers the same set, and fix offers no row for it.
  leg_begin fix-utf16 "a UTF-16 file is no source, as dart analyze reads it"
  make_pkg "$base/u16" "u16"
  python3 - "$base/u16/lib" <<'PY'
import sys
lib = sys.argv[1]
open(lib + '/le.dart', 'wb').write(b'\xff\xfe' + "import 'dart:io';\nint x = 1;\n".encode('utf-16-le'))
open(lib + '/be.dart', 'wb').write(b'\xfe\xff' + "int y = 2;\n".encode('utf-16-be'))
open(lib + '/bad.dart', 'wb').write(b'int w = ;\n// \xff\n')
open(lib + '/main.dart', 'w').write("import 'le.dart';\nexport 'bad.dart';\nint z = x;\n")
PY
  if [ -x "$DARTQ_DART_SDK/bin/dart" ]; then
    run_dartq_in fix-utf16-engine "$base/u16" analyze --engine --format=json --sdk-path "$DARTQ_DART_SDK" .
    ( cd "$base/u16" && "$DARTQ_DART_SDK/bin/dart" analyze --format=json . ) \
      >"$EVIDENCE/fix-utf16-oracle.out" 2>&1
    local u16_norm='import json,sys
d=json.load(open(sys.argv[1]))
print(sorted((x["code"],x["location"]["file"].rsplit("/",1)[-1],x["location"]["range"]["start"]["line"],x["location"]["range"]["start"]["column"]) for x in d["diagnostics"]))'
    assert_eq "$(python3 -c "$u16_norm" "$(out_file fix-utf16-engine)")" \
      "$(python3 -c "$u16_norm" "$EVIDENCE/fix-utf16-oracle.out")" \
      "the engine face answers dart analyze's set"
  else
    skip "no Dart SDK at $DARTQ_DART_SDK (the oracle comparison)"
  fi
  run_dartq_in fix-utf16-dry "$base/u16" fix --dry-run lib
  assert_not_contains "$(cat "$(out_file fix-utf16-dry)")" "file:lib/le.dart" "no row for the UTF-16 LE file"
  assert_not_contains "$(cat "$(out_file fix-utf16-dry)")" "file:lib/be.dart" "no row for the UTF-16 BE file"
  assert_not_contains "$(cat "$(out_file fix-utf16-dry)")" "file:lib/bad.dart" "no row for the file with a stray byte"

  # --- fix: changed-under-us is refused, not clobbered -------------------
  # The snapshot contract: every row of a file's set is computed from one
  # text (the engine pass's), and the apply writes only while the file
  # still holds exactly that text — any edit since refuses the whole set
  # as `stale`, and the bytes on disk stay what the concurrent editor
  # wrote. The edit below keeps the import line (and so every anchor)
  # intact while making the import used: an anchor-only check would
  # still delete it.
  #
  # The concurrent write must land between the engine pass's read of
  # main.dart and the apply. The fixture engineers that window open:
  # `analysis_options.yaml` excludes lib/src from the engine pass (the
  # pre-window — spawn, SDK discovery, assembly, a two-file engine pass —
  # measures 10 to 100 ms by machine and SDK layout) while its
  # `linter.rules` entry keeps the collect loop's enable set non-none, so
  # every filler file under lib/src is stat+read+parsed by the loop
  # (~0.25 s or more of window). Each attempt writes later than the last
  # (+50 ms up to +400 ms), so the write lands inside the window on any
  # of them. `cannot-ignore` keeps unused_import's ignore-comment offers
  # out of the set, so the doc's single row is the mechanical import
  # removal and the byte-exact verdicts below hold. A missed window
  # answers no row (the write came first: the import is used) or
  # `applied` (the run finished first), never a false `stale`.
  leg_begin fix-stale "a file changed under the fix run is refused as stale, not clobbered"
  make_pkg "$base/st" "st"
  wf "$base/st/analysis_options.yaml" 'analyzer:
  exclude:
    - lib/src
  cannot-ignore:
    - unused_import
linter:
  rules:
    - prefer_final_locals
'
  wf "$base/st/lib/helper.dart" 'int helper() => 1;
'
  wf "$base/st/lib/main.dart" "import 'helper.dart';

int main() => 2;
"
  gen_files "$base/st" 2500 stalefill 60
  local attempt=0 stale_rc=0 doc="" delay
  for delay in 0.05 0.1 0.15 0.2 0.3 0.4; do
    attempt=$((attempt + 1))
    wf "$base/st/lib/main.dart" "import 'helper.dart';

int main() => 2;
"
    "$DARTQ" fix "$base/st/lib" \
      >"$EVIDENCE/fix-stale-$attempt.out" 2>"$EVIDENCE/fix-stale-$attempt.err" &
    local fix_pid=$!
    sleep "$delay"
    # The concurrent edit mid-collect: the import becomes used.
    wf "$base/st/lib/main.dart" "import 'helper.dart';

int main() => helper();
"
    stale_rc=0
    wait "$fix_pid" || stale_rc=$?
    doc="$(cat "$EVIDENCE/fix-stale-$attempt.out")"
    case "$doc" in *outcome:stale*) break ;; esac
  done
  assert_eq "$stale_rc" 0 "a stale outcome is data, not a failed run"
  if [ "$attempt" -gt 1 ]; then
    ok "the concurrent edit landed inside the collect-to-apply window (attempt $attempt)"
  fi
  if grep -q 'outcome:stale' "$EVIDENCE/fix-stale-$attempt.out"; then
    ok "the lon document records the stale outcome"
  else
    bad "the lon document records the stale outcome" \
      "attempts=$attempt out=$(head -c 300 "$EVIDENCE/fix-stale-$attempt.out") err=$(head -c 200 "$EVIDENCE/fix-stale-$attempt.err")"
  fi
  assert_contains "$doc" "summary:{applied:0 stale:1}" \
    "the run applied nothing: the drifted row was refused whole"
  assert_eq "$(cat "$base/st/lib/main.dart")" "import 'helper.dart';

int main() => helper();" \
    "the concurrent edit's bytes survive (not reverted, not clobbered)"

  # --- rename --write: the clean apply ---------------------------------
  leg_begin rename-write "rename --write rewrites both files and prints the record"
  make_pkg "$base/rn" "rn"
  # lib/a.dart:1 `int alpha() => 1;` — column 5 is the `a` of `alpha`.
  wf "$base/rn/lib/a.dart" 'int alpha() => 1;
'
  wf "$base/rn/lib/b.dart" "import 'a.dart';

int beta() => alpha();
"
  run_dartq_in rename-dry "$base/rn" rename "lib/a.dart:1:5" --new-name zulu --sdk "$base/sdk"
  assert_eq "$DQ_RC" 0 "the dry run prints the edit set"
  assert_contains "$(cat "$(out_file rename-dry)")" 'new_name:zulu' \
    "the lon document carries the vocabulary edit set"
  assert_contains "$(cat "$base/rn/lib/a.dart")" "alpha" "the dry run wrote nothing"
  run_dartq_in rename-write "$base/rn" rename "lib/a.dart:1:5" --new-name zulu \
    --sdk "$base/sdk" --write
  assert_eq "$DQ_RC" 0 "the write run applies in place"
  assert_contains "$(cat "$base/rn/lib/a.dart")" "int zulu() => 1;" "a.dart was renamed"
  assert_contains "$(cat "$base/rn/lib/b.dart")" "zulu();" "b.dart's use was renamed"

  # --- a file opening with a byte order mark ----------------------------
  # Every offset and column counts from past the BOM, as `dart analyze`'s
  # do: the fix rows, the rename edit set and its anchor. The applies keep
  # the BOM in front, and an edit made while either verb runs is refused
  # with the concurrent bytes kept.
  leg_begin fix-bom "fix and rename count past a BOM, keep it, and refuse a concurrent edit"
  local bom
  bom="$(printf '\357\273\277')"
  make_pkg "$base/bom" "bom"
  wf "$base/bom/lib/helper.dart" 'int helper() => 1;
'
  wf "$base/bom/lib/main.dart" "${bom}import 'helper.dart';

int main() => 2;
"
  run_dartq_in fix-bom-dry "$base/bom" fix --dry-run lib
  assert_contains "$(cat "$(out_file fix-bom-dry)")" '{off:0 len:22 text:"" src:builtin-semantic role:primary anchor:{line:1 col:1' \
    "the import removal counts from past the BOM"
  run_dartq_in fix-bom-role "$base/bom" fix --role ignore_line lib
  assert_eq "$(cat "$base/bom/lib/main.dart")" "${bom}// ignore: unused_import
import 'helper.dart';

int main() => 2;" "a line-1 ignore comment lands after the BOM"
  wf "$base/bom/lib/main.dart" "${bom}import 'helper.dart';

int main() => 2;
"
  run_dartq_in fix-bom-apply "$base/bom" fix lib
  assert_contains "$(cat "$(out_file fix-bom-apply)")" "summary:{applied:1 stale:0}" \
    "the apply writes the row"
  assert_eq "$(cat "$base/bom/lib/main.dart")" "${bom}
int main() => 2;" "the apply keeps the BOM"

  wf "$base/bom/lib/a.dart" "${bom}int alpha() => 1;
"
  wf "$base/bom/lib/b.dart" "${bom}import 'a.dart';

int beta() => alpha();
"
  run_dartq_in rename-bom-dry "$base/bom" rename "lib/a.dart:1:5" --new-name zulu --sdk "$base/sdk"
  assert_contains "$(cat "$(out_file rename-bom-dry)")" "a.dart 4 5 1 5" \
    "the rename edit set counts from past the BOM"
  run_dartq_in rename-bom-write "$base/bom" rename "lib/a.dart:1:5" --new-name zulu \
    --sdk "$base/sdk" --write
  assert_eq "$DQ_RC" 0 "rename --write applies in a BOM'd file"
  assert_eq "$(cat "$base/bom/lib/a.dart")" "${bom}int zulu() => 1;" "a.dart keeps its BOM"
  assert_contains "$(cat "$base/bom/lib/b.dart")" "${bom}import 'a.dart';" "b.dart keeps its BOM"
  assert_contains "$(cat "$base/bom/lib/b.dart")" "zulu();" "b.dart's use was renamed"

  # The concurrent edits: the collect-to-apply window the fix-stale case
  # above opens (filler files the engine pass excludes), and for rename
  # the engine pass over the filler, each attempt writing later.
  wf "$base/bom/analysis_options.yaml" 'analyzer:
  exclude:
    - lib/src
  cannot-ignore:
    - unused_import
linter:
  rules:
    - prefer_final_locals
'
  gen_files "$base/bom" 2500 bomfill 60
  local verdict=""
  for delay in 0.05 0.1 0.15 0.2 0.3 0.4; do
    wf "$base/bom/lib/main.dart" "${bom}import 'helper.dart';

int main() => 2;
"
    "$DARTQ" fix "$base/bom/lib" >"$EVIDENCE/fix-bom-stale.out" 2>"$EVIDENCE/fix-bom-stale.err" &
    local fix_pid=$!
    sleep "$delay"
    wf "$base/bom/lib/main.dart" "${bom}import 'helper.dart';

int main() => helper();
"
    wait "$fix_pid"
    case "$(cat "$EVIDENCE/fix-bom-stale.out")" in *outcome:stale*) verdict=stale; break ;; esac
  done
  assert_eq "$verdict" stale "fix refuses a BOM'd file edited while it runs"
  assert_eq "$(cat "$base/bom/lib/main.dart")" "${bom}import 'helper.dart';

int main() => helper();" "the concurrent edit's bytes survive, BOM included"

  rm -f "$base/bom/analysis_options.yaml"
  verdict=""
  for delay in 0.05 0.1 0.15 0.2 0.3 0.4 0.6 0.8; do
    wf "$base/bom/lib/a.dart" "${bom}int zulu() => 1;
"
    ( cd "$base/bom" && "$DARTQ" rename lib/a.dart:1:5 --new-name yank --sdk "$base/sdk" --write \
      >"$EVIDENCE/rename-bom-stale.out" 2>"$EVIDENCE/rename-bom-stale.err" ) &
    local rename_pid=$!
    sleep "$delay"
    wf "$base/bom/lib/a.dart" "${bom}int zulu() => 1; // edited
"
    wait "$rename_pid"
    case "$(cat "$EVIDENCE/rename-bom-stale.err")" in *"changed since the analysis"*) verdict=stale; break ;; esac
  done
  assert_eq "$verdict" stale "rename --write refuses a BOM'd file edited while it runs"
  assert_eq "$(cat "$base/bom/lib/a.dart")" "${bom}int zulu() => 1; // edited" \
    "the concurrent edit's bytes survive, BOM included"

  # --- rename: outside-workspace refusal --------------------------------
  # A path dependency: renaming `extra` at its use proposes edits in the
  # dependency's own file — outside the --dir workspace — which --write
  # must refuse before touching anything.
  leg_begin rename-refusal "rename refuses edits outside the workspace with a clear error"
  make_pkg "$base/pd/pg" "pg"
  make_pkg "$base/pd/dep" "dep"
  wf "$base/pd/dep/lib/extra.dart" 'int extra() => 1;
'
  python3 - "$base/pd/pg/.dart_tool/package_config.json" <<'PYEOF'
import json, sys
path = sys.argv[1]
config = json.load(open(path))
config["packages"].append(
    {"name": "dep", "rootUri": "../../dep", "packageUri": "lib/", "languageVersion": "3.5"})
open(path, "w").write(json.dumps(config))
PYEOF
  wf "$base/pd/pg/pubspec.yaml" 'name: pg
environment:
  sdk: ^3.5.0
dependencies:
  dep:
    path: ../dep
'
  # main.dart line 3 `int main() => extra();` — `e` of extra at column 15.
  wf "$base/pd/pg/lib/main.dart" "import 'package:dep/extra.dart';

int main() => extra();
"
  run_dartq_in rename-outside "$base/pd/pg" rename "lib/main.dart:3:15" --new-name zulu \
    --sdk "$base/sdk" --write
  assert_eq "$DQ_RC" 64 "the outside-workspace edit set is the usage tier"
  assert_contains "$(err_of rename-outside)" "error:outside_workspace" \
    "the refusal names its reason"
  assert_contains "$(err_of rename-outside)" "workspace:$base/pd/pg" \
    "the refusal document names the workspace it defends"
  assert_contains "$(err_of rename-outside)" "dep/lib/extra.dart]" \
    "every out-of-boundary file is listed (the dependency's own file)"
  assert_contains "$(cat "$base/pd/pg/lib/main.dart")" "extra();" "the consumer file is untouched"
  assert_contains "$(cat "$base/pd/dep/lib/extra.dart")" "int extra() => 1;" \
    "the dependency file is untouched"
  unset DART_SDK
}
