# Differential parity fuzz corpus

`scripts/fuzz-parity.sh` (see its `--help`) edits a corpus step by step
and compares `dartq analyze` / `dartq test` against `dart analyze` /
`dart test` / `flutter test` after every step.

- `workspace/` — the analyze corpus: a pub workspace (`core`, `feature`,
  `app`) whose members' `analysis_options.yaml` include the root's, a
  path analyzer plugin (`tools/probe_lints`, rules `no_foo`,
  `foo_has_bar`, `listed`) and the file that plugin reads
  (`packages/*/listed.txt`). The harness copies it and runs `pub get` in
  the copy; the tracked tree is never resolved.
- `regressions/` — reproductions the shrinker saved for divergences that
  were fixed. Each replays with `scripts/fuzz-parity.sh --scenario FILE`;
  CI replays them all (`fuzz-parity` job in `.github/workflows/ci.yml`).

The test face uses `tests/testface/dart_pkg` and
`tests/testface/flutter_pkg`. Any other workspace is an external corpus:
`--corpus DIR [--target MEMBER] --in-place`, never committed here.
