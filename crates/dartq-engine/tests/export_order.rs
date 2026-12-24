//! Output determinism of the export-scope order: which name an
//! `ambiguous_export` reports is the oracle's (the target's declaration
//! order, a `show` clause's written order over it) and never the order the
//! engine interned names in — that order moves with a parallel scan and
//! with whatever an engine read before, so repeated, concurrent and
//! differently-seeded runs must answer the same bytes.

mod common;

use common::Fixture;
use dartq_engine::{CancellationToken, Engine};

/// Two libraries declare the same two names, in the order `Zeta, Alpha`.
const TWINS: &str = "var Zeta = 0;\nvar Alpha = 0;\n";

fn fixture(second_export: &str) -> Fixture {
    let app = format!("export 'a.dart';\n{second_export}\n");
    Fixture::new(&[
        ("lib/a.dart", TWINS),
        ("lib/b.dart", TWINS),
        ("lib/app.dart", Box::leak(app.into_boxed_str())),
    ])
}

/// The `ambiguous_export` messages of one cold run, the engine's interner
/// first seeded with `seed` (in that order).
fn ambiguous_messages(fixture: &Fixture, seed: &[&str]) -> Vec<String> {
    let mut engine: Engine = fixture.engine();
    for name in seed {
        engine.strings().intern(name);
    }
    engine.discover_workspace().expect("discovery");
    let diagnostics = engine
        .analyze(&[], &mut |_| {}, &CancellationToken::default())
        .expect("analyze");
    let messages: Vec<String> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.name == "ambiguous_export")
        .map(|diagnostic| diagnostic.message.to_string())
        .collect();
    let again = engine
        .analyze(&[], &mut |_| {}, &CancellationToken::default())
        .expect("warm analyze");
    assert_eq!(again, diagnostics, "a warm re-run answers the same rows");
    messages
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
