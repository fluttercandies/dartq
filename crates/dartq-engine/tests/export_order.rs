//! Output determinism of the export-scope order: which name an
//! `ambiguous_export` reports is the oracle's (the target's declaration
//! order, re-exports in directive order, a `show` clause's written order
//! over it) and never the order the engine interned names or registered
//! libraries in — those move with a parallel scan and with whatever an
//! engine read before, so repeated, concurrent, differently-seeded and
//! incremental runs must answer the same bytes.

mod common;

use common::Fixture;
use dartq_diagnostics::Diagnostic;
use dartq_engine::{CancellationToken, Engine};

/// Two libraries declare the same two names, in the order `Zeta, Alpha`.
const TWINS: &str = "var Zeta = 0;\nvar Alpha = 0;\n";

fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

fn fixture(second_export: &str) -> Fixture {
    Fixture::new(&[
        ("lib/a.dart", TWINS),
        ("lib/b.dart", TWINS),
        (
            "lib/app.dart",
            leak(format!("export 'a.dart';\n{second_export}\n")),
        ),
    ])
}

/// `app` exports `m` (both names), then `l`, which re-exports `Zeta` from
/// `p` and `Alpha` from `q` in the directive order `l_exports` writes.
fn reexport_fixture(l_exports: &str) -> Fixture {
    Fixture::new(&[
        ("lib/m.dart", TWINS),
        ("lib/p.dart", "var Zeta = 0;\n"),
        ("lib/q.dart", "var Alpha = 0;\n"),
        ("lib/l.dart", leak(l_exports.to_owned())),
        ("lib/app.dart", "export 'm.dart';\nexport 'l.dart';\n"),
    ])
}

fn analyze(engine: &mut Engine) -> Vec<Diagnostic> {
    engine
        .analyze(&[], &mut |_| {}, &CancellationToken::default())
        .expect("analyze")
}

fn ambiguous(diagnostics: &[Diagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.name == "ambiguous_export")
        .map(|diagnostic| diagnostic.message.to_string())
        .collect()
}

/// The `ambiguous_export` messages of one cold run, the engine's interner
/// first seeded with `seed` (in that order).
fn ambiguous_messages(fixture: &Fixture, seed: &[&str]) -> Vec<String> {
    let mut engine: Engine = fixture.engine();
    for name in seed {
        let _ = engine.strings().intern(name);
    }
    engine.discover_workspace().expect("discovery");
    let diagnostics = analyze(&mut engine);
    assert_eq!(
        analyze(&mut engine),
        diagnostics,
        "a warm re-run answers the same rows"
    );
    ambiguous(&diagnostics)
}

fn assert_names(fixture: &Fixture, name: &str) {
    let seeds: [&[&str]; 3] = [&[], &["Alpha", "Zeta"], &["Zeta", "Alpha"]];
    let expected = ambiguous_messages(fixture, &[]);
    assert_eq!(expected.len(), 1, "{expected:?}");
    assert!(
        expected[0].starts_with(&format!("The name '{name}' ")),
        "{expected:?}"
    );
    for seed in seeds {
        assert_eq!(ambiguous_messages(fixture, seed), expected, "seed {seed:?}");
    }
    std::thread::scope(|scope| {
        let runs: Vec<_> = seeds
            .iter()
            .map(|seed| scope.spawn(move || ambiguous_messages(fixture, seed)))
            .collect();
        for run in runs {
            assert_eq!(run.join().expect("run"), expected, "concurrent run");
        }
    });
}

#[test]
fn ambiguous_export_names_the_first_declared_name() {
    assert_names(&fixture("export 'b.dart';"), "Zeta");
}

#[test]
fn ambiguous_export_names_the_first_shown_name() {
    assert_names(&fixture("export 'b.dart' show Alpha, Zeta;"), "Alpha");
}

/// Re-exported names enter a scope in directive order (`dart analyze`
/// 3.12: `export 'q.dart'; export 'p.dart';` names `Alpha`, the reverse
/// order `Zeta`), not in the order the exported libraries registered.
#[test]
fn ambiguous_export_follows_reexport_directive_order() {
    assert_names(
        &reexport_fixture("export 'q.dart';\nexport 'p.dart';\n"),
        "Alpha",
    );
    assert_names(
        &reexport_fixture("export 'p.dart';\nexport 'q.dart';\n"),
        "Zeta",
    );
}

/// A library that joins a resident engine late takes a later library id
/// than a cold run gives it; the answer must not move.
#[test]
fn a_late_library_answers_as_a_cold_run() {
    let fixture = reexport_fixture("export 'q.dart';\nexport 'p.dart';\n");
    let cold = ambiguous_messages(&fixture, &[]);
    let q = fixture.path("lib/q.dart");
    let source = std::fs::read(&q).expect("q");
    std::fs::remove_file(&q).expect("remove q");
    let mut engine = fixture.engine();
    engine.discover_workspace().expect("discovery");
    analyze(&mut engine);
    std::fs::write(&q, &source).expect("restore q");
    engine.set_content(&q, &source);
    assert_eq!(ambiguous(&analyze(&mut engine)), cold);
}
