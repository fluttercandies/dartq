//! A property access left unfinished above an `await` or a name parses as
//! a prefixed-type declaration with a synthetic `;`, which the analyzer's
//! AST builder reads back as the statements meant (dart-lang/sdk#53964):
//! the rows are the declaration's parse errors plus what the rewritten
//! statements resolve to — the oracle rows of the parser corpus's
//! `test_recovery_propertyAccess_before*` cases.

mod common;

use common::{Fixture, diagnostic_summary};
use dartq_engine::{CancellationToken, EngineEvent};

fn rows(source: &str) -> Vec<String> {
    let fixture = Fixture::with_language_version(&[("lib/main.dart", source)], "3.13");
    let mut engine = fixture.engine();
    engine.discover_workspace().expect("discovery");
    engine.set_content(&fixture.path("lib/main.dart"), source.as_bytes());
    let out = engine
        .analyze(&[], &mut |_: EngineEvent| {}, &CancellationToken::default())
        .expect("analyze");
    let mut rows = diagnostic_summary(&engine, &out);
    rows.sort();
    rows
}

#[test]
fn await_typed_declaration_reads_as_a_property_access_and_an_await() {
    let source = "void f() async {\n  x.\n  await y.foo();\n}\n";
    let (x, y) = (source.find("x.").unwrap(), source.find("y.").unwrap());
    assert_eq!(
        rows(source),
        [
            format!("Error|main.dart|expected_token|{y}"),
            format!("Error|main.dart|undefined_identifier|{x}"),
            format!("Error|main.dart|undefined_identifier|{y}"),
        ]
    );
}

#[test]
fn await_named_declaration_keeps_the_access_and_drops_the_name() {
    let source = "void f() async {\n  x.foo\n  await y.bar();\n}\n";
    let (x, at, y) = (
        source.find("x.").unwrap(),
        source.find("await").unwrap(),
        source.find("y.").unwrap(),
    );
    assert_eq!(
        rows(source),
        [
            format!("Error|main.dart|async_keyword_used_as_identifier|{at}"),
            format!("Error|main.dart|expected_token|{at}"),
            format!("Error|main.dart|undefined_identifier|{x}"),
            format!("Error|main.dart|undefined_identifier|{y}"),
        ]
    );
}

#[test]
fn identifier_named_declaration_keeps_the_access_and_drops_the_name() {
    let source = "void f() {\n  x.foo\n  bar();\n}\n";
    let (x, bar) = (source.find("x.").unwrap(), source.find("bar").unwrap());
    assert_eq!(
        rows(source),
        [
            format!("Error|main.dart|expected_token|{bar}"),
            format!("Error|main.dart|undefined_identifier|{x}"),
        ]
    );
}
