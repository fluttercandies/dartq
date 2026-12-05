//! One Dart file's facts for the library cache: its conservative API
//! signature and the directive URIs its library graph edges come from.
//!
//! The analyzer's own API signature (`unlinked_api_signature.dart`) is the
//! token stream of a unit minus the bodies of top-level functions and of
//! class, mixin, enum and extension members (their `async`/`sync*`
//! modifiers stay), minus some field initializers, plus the body facts
//! `invokesSuperSelf` and a mixin's `superInvokedNames`. A change outside
//! that signature cannot change another library's diagnostics; the cache
//! relies on exactly that.
//!
//! This signature drops less, so it is the same or stricter:
//!
//! * the bodies of those same declarations only — never an extension
//!   type's member bodies (the analyzer keeps them), never a closure or
//!   any initializer (field and variable initializers, constructor
//!   initializer lists and default values all stay);
//! * a body that holds a `super` token stays whole, which covers both
//!   super-invocation facts without computing them;
//! * comments and whitespace are not tokens; the `// @dart=` comment
//!   (the feature set) is added back from every line that spells
//!   `@dart`.
//!
//! A file the scanner or the parser reports any diagnostic for, or whose
//! directive URIs are not plain string literals, has no facts: its
//! library and every library depending on it are not cached.

use dartq_language::{FeatureSet, LanguageVersion};
use dartq_parser::{DeclarationKind, ExperimentalFlag, Message, ParserFeatures, ParserListener};
use dartq_scanner::{Keyword, ScanConfig, TokenKind, TokenTable};
use serde::{Deserialize, Serialize};

type Token = dartq_parser::TokenSpan;

/// A directive edge's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum Edge {
    Import,
    Export,
    Part,
    PartOf,
}

/// What the library graph needs of one file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Facts {
    /// The conservative API signature.
    pub api: [u8; 16],
    /// Every string literal of every directive, by directive kind: the
    /// URI, every conditional URI, and the conditions' values (resolving
    /// a value as a URI only adds an edge, which is stricter).
    pub uris: Vec<(Edge, String)>,
    /// Whether the file is a part (`part of`).
    pub part: bool,
    /// The dotted name of a `library` directive, or of a `part of`
    /// directive's name form.
    pub name: Option<String>,
}

/// The facts of `source` under its package's language version
/// (`None`: the latest), or `None` when the file is not one this
/// signature understands.
pub(crate) fn facts(source: &str, version: Option<LanguageVersion>) -> Option<Facts> {
    let mut features = version.map_or_else(FeatureSet::latest, FeatureSet::for_language_version);
    let mut scanned = scan(source, features);
    if let Some(version) = scanned.language_version_override {
        features = FeatureSet::for_language_version(version);
        scanned = scan(source, features);
    }
    if !scanned.diagnostics.is_empty() {
        return None;
    }
    let tokens = &scanned.tokens;
    let mut collector = Collector::new(source, tokens);
    dartq_parser::Parser::new(
        source,
        tokens,
        ParserFeatures::from_feature_set(features),
        &mut collector,
    )
    .parse_unit();
    if collector.failed || collector.directive.is_some() {
        return None;
    }
    let mut out = Vec::with_capacity(source.len() / 2);
    out.extend_from_slice(b"dartq-api-1\0");
    // The package's language version, a leg of the analyzer's own cycle
    // signature.
    if let Some(version) = version {
        out.extend_from_slice(&version.major.to_le_bytes());
        out.extend_from_slice(&version.minor.to_le_bytes());
    }
    // The feature set: every line that spells `@dart`, wherever it sits.
    for line in source.lines().filter(|line| line.contains("@dart")) {
        push(&mut out, line.trim().as_bytes());
    }
    out.push(0xff);
    let mut skipped = collector.skipped.iter().peekable();
    let mut index = 0;
    while index < tokens.len() {
        if let Some(&&(begin, end)) = skipped.peek()
            && index == begin as usize
        {
            out.extend_from_slice(b"\0{}");
            index = end as usize + 1;
            skipped.next();
            continue;
        }
        let token = tokens.as_slice()[index];
        if token.kind != TokenKind::Eof {
            push(&mut out, tokens.lexeme(source, index).as_bytes());
        }
        index += 1;
    }
    let mut api = [0u8; 16];
    api.copy_from_slice(&blake3::hash(&out).as_bytes()[..16]);
    Some(Facts {
        api,
        uris: collector.uris,
        part: collector.part,
        name: collector.name,
    })
}

fn scan(source: &str, features: FeatureSet) -> dartq_scanner::ScanResult {
    let file = dartq_source::FileTable::default().intern(std::path::Path::new("api"));
    dartq_scanner::scan(source, ScanConfig::from_feature_set(features), file)
}

fn push(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// The parser events the facts come from.
struct Collector<'a> {
    source: &'a str,
    tokens: &'a TokenTable,
    failed: bool,
    /// The function bodies seen since the open declaration began, as
    /// inclusive token ranges.
    bodies: Vec<(u32, u32)>,
    /// The bodies the signature leaves out, in token order.
    skipped: Vec<(u32, u32)>,
    /// The open directive and the string tokens it holds so far.
    directive: Option<(Edge, Vec<u32>)>,
    uris: Vec<(Edge, String)>,
    part: bool,
    name: Option<String>,
}

impl<'a> Collector<'a> {
    fn new(source: &'a str, tokens: &'a TokenTable) -> Self {
        Self {
            source,
            tokens,
            failed: false,
            bodies: Vec::new(),
            skipped: Vec::new(),
            directive: None,
            uris: Vec::new(),
            part: false,
            name: None,
        }
    }

    /// The lexemes strictly between `after` and `before`, concatenated:
    /// a dotted name.
    fn name_between(&mut self, after: Token, before: Token) {
        let (from, to) = (after.id as usize + 1, before.id as usize);
        if to > self.tokens.len() || from > to {
            self.failed = true;
            return;
        }
        let name: String = (from..to)
            .map(|index| self.tokens.lexeme(self.source, index))
            .collect();
        self.name = Some(name);
    }

    fn body(&mut self, begin: Token, end: Token) {
        self.bodies.push((begin.id, end.id));
    }

    /// A declaration whose body the analyzer's signature drops ended at
    /// `end`: its body is the recorded one ending there, unless it holds
    /// a `super` token.
    fn declaration(&mut self, kind: DeclarationKind, end: Token) {
        let bodies = std::mem::take(&mut self.bodies);
        let dropped = matches!(
            kind,
            DeclarationKind::TopLevel
                | DeclarationKind::Class
                | DeclarationKind::Mixin
                | DeclarationKind::Enum
                | DeclarationKind::Extension
        );
        if !dropped {
            return;
        }
        let Some(&(begin, end)) = bodies.iter().find(|(_, last)| *last == end.id) else {
            return;
        };
        let len = self.tokens.len() as u32;
        if begin >= len || end >= len || begin > end {
            self.failed = true;
            return;
        }
        let supers = self.tokens.as_slice()[begin as usize..=end as usize]
            .iter()
            .any(|token| token.kind == TokenKind::Keyword(Keyword::Super));
        if supers {
            return;
        }
        // Declarations end in token order, and a dropped body never
        // contains another declaration's.
        if self.skipped.last().is_some_and(|&(_, last)| last >= begin) {
            self.failed = true;
            return;
        }
        self.skipped.push((begin, end));
    }

    fn open(&mut self, edge: Edge) {
        if self.directive.is_some() {
            self.failed = true;
        }
        self.directive = Some((edge, Vec::new()));
    }

    fn close(&mut self) {
        let Some((edge, strings)) = self.directive.take() else {
            self.failed = true;
            return;
        };
        for id in strings {
            match self.uri(id) {
                Some(uri) => self.uris.push((edge, uri)),
                None => self.failed = true,
            }
        }
    }

    /// A plain single-line string literal's value: no raw, triple-quoted,
    /// escaped or interpolated spelling.
    fn uri(&self, id: u32) -> Option<String> {
        let token = self.tokens.get(id as usize)?;
        if token.kind != TokenKind::String {
            return None;
        }
        let lexeme = self.tokens.lexeme(self.source, id as usize);
        let quote = lexeme.chars().next()?;
        if !matches!(quote, '\'' | '"') || lexeme.len() < 2 || !lexeme.ends_with(quote) {
            return None;
        }
        let value = &lexeme[1..lexeme.len() - 1];
        (!value.contains(['\\', '$', '\'', '"', '\n', '\r'])).then(|| value.to_owned())
    }
}

#[allow(unused_variables)]
impl ParserListener for Collector<'_> {
    fn handle_recoverable_error(&mut self, message: Message, start: Token, end: Token) {
        self.failed = true;
    }

    fn handle_experiment_not_enabled(&mut self, flag: ExperimentalFlag, begin: Token, end: Token) {
        self.failed = true;
    }

    fn begin_import(&mut self, import_keyword: Token) {
        self.open(Edge::Import);
    }

    fn end_import(&mut self, import_keyword: Token, semicolon: Option<Token>) {
        if semicolon.is_none() {
            self.failed = true;
        }
        self.close();
    }

    fn handle_recover_import(&mut self, semicolon: Option<Token>) {
        self.failed = true;
    }

    fn begin_export(&mut self, token: Token) {
        self.open(Edge::Export);
    }

    fn end_export(&mut self, export_keyword: Token, semicolon: Token) {
        self.close();
    }

    fn begin_part(&mut self, token: Token) {
        self.open(Edge::Part);
    }

    fn end_part(&mut self, part_keyword: Token, semicolon: Token) {
        self.close();
    }

    fn begin_part_of(&mut self, token: Token) {
        self.open(Edge::PartOf);
    }

    fn end_part_of(&mut self, part_keyword: Token, of_kw: Token, semicolon: Token, has_name: bool) {
        if self.part {
            self.failed = true;
        }
        self.part = true;
        if has_name {
            self.name_between(of_kw, semicolon);
        }
        self.close();
    }

    fn end_library_name(&mut self, library_keyword: Token, semicolon: Token, has_name: bool) {
        if has_name {
            self.name_between(library_keyword, semicolon);
        }
    }

    fn begin_literal_string(&mut self, token: Token) {
        if let Some((_, strings)) = &mut self.directive {
            strings.push(token.id);
        }
    }

    fn end_literal_string(&mut self, interpolation_count: usize, end: Token) {
        if interpolation_count > 0 && self.directive.is_some() {
            self.failed = true;
        }
    }

    fn handle_adjacent_string_literals(&mut self, start: Token, literal_count: usize) {
        if self.directive.is_some() {
            self.failed = true;
        }
    }

    fn end_block_function_body(&mut self, count: usize, begin: Token, end: Token) {
        self.body(begin, end);
    }

    fn handle_expression_function_body(&mut self, arrow: Token, end: Option<Token>) {
        if let Some(end) = end {
            self.body(arrow, end);
        }
    }

    fn handle_function_body_skipped(&mut self, begin: Token, end: Token, is_expression_body: bool) {
        self.body(begin, end);
    }

    fn end_top_level_method(&mut self, begin: Token, get_or_set: Option<Token>, end: Token) {
        self.declaration(DeclarationKind::TopLevel, end);
    }

    fn end_method(
        &mut self,
        kind: DeclarationKind,
        get_or_set: Option<Token>,
        begin: Token,
        begin_param: Token,
        begin_initializers: Option<Token>,
        end: Token,
    ) {
        self.declaration(kind, end);
    }

    fn end_constructor(
        &mut self,
        kind: DeclarationKind,
        begin: Token,
        new_kw: Option<Token>,
        begin_param: Token,
        begin_initializers: Option<Token>,
        end: Token,
    ) {
        self.declaration(kind, end);
    }

    fn end_factory(&mut self, kind: DeclarationKind, begin: Token, factory: Token, end: Token) {
        self.declaration(kind, end);
    }

    fn end_top_level_fields(
        &mut self,
        augment_kw: Option<Token>,
        abstract_kw: Option<Token>,
        external_kw: Option<Token>,
        static_kw: Option<Token>,
        covariant_kw: Option<Token>,
        late_kw: Option<Token>,
        var_final_or_const: Option<Token>,
        count: usize,
        begin: Token,
        end: Token,
    ) {
        self.bodies.clear();
    }

    fn end_fields(
        &mut self,
        kind: DeclarationKind,
        abstract_kw: Option<Token>,
        augment_kw: Option<Token>,
        external_kw: Option<Token>,
        static_kw: Option<Token>,
        covariant_kw: Option<Token>,
        late_kw: Option<Token>,
        var_final_or_const: Option<Token>,
        count: usize,
        begin: Token,
        end: Token,
    ) {
        self.bodies.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unit holding one of every declaration and directive shape.
    const BASE: &str = r#"
library base;

import 'dart:async';
import 'a.dart' if (dart.library.io) 'a_io.dart' as a show A;
export 'b.dart' hide B;
part 'c.dart';

@Deprecated('x')
typedef Callback = void Function(int value);

const top = 1;
final typed = compute(1);
int typedInit = 2;
var closure = () { return 3; };

int compute(int x, [int y = 4]) {
  return x + y;
}

int arrow(int x) => x * 2;

Future<void> later() async {
  await null;
}

int get getter { return 5; }

abstract class Shape {
  const Shape(this.sides) : assert(sides > 0);
  final int sides;
  final String label = 'shape';
  static int count = 0;
  Shape.named() : sides = 1 { count++; }
  factory Shape.make() { return const Square(); }
  double area() { return 0; }
  int get corners => sides;
  void describe() { super.toString(); }
}

class Square extends Shape {
  const Square() : super(4);
}

mixin Walker on Shape {
  void walk() { print('walk'); }
  void step() { super.describe(); }
}

enum Color {
  red, green;
  int shade() { return index; }
}

extension Twice on int {
  int twice() { return this * 2; }
}

extension type Meters(int value) {
  int doubled() { return value * 2; }
}
"#;

    fn api(source: &str) -> [u8; 16] {
        facts(source, None)
            .unwrap_or_else(|| panic!("the fixture parses:\n{source}"))
            .api
    }

    fn edit(from: &str, to: &str) -> String {
        assert!(BASE.contains(from), "the fixture spells {from:?}");
        BASE.replacen(from, to, 1)
    }

    /// Body-only edits of the declarations the analyzer drops bodies of
    /// keep the signature; so do comments and whitespace.
    #[test]
    fn body_edits_keep_the_signature() {
        let base = api(BASE);
        for (from, to) in [
            ("return x + y;", "return x - y + 0;"),
            ("=> x * 2;", "=> x * 3 + 1;"),
            ("await null;", "await Future<void>.value();"),
            (
                "int get getter { return 5; }",
                "int get getter { return 6; }",
            ),
            ("{ count++; }", "{ count += 2; }"),
            ("{ return const Square(); }", "{ return Square(); }"),
            (
                "double area() { return 0; }",
                "double area() { return 1.5; }",
            ),
            ("=> sides;", "=> sides + 0;"),
            ("print('walk');", "print('run');"),
            ("{ return index; }", "{ return index + 1; }"),
            ("{ return this * 2; }", "{ return this + this; }"),
            ("const top = 1;", "// a comment\nconst  top =\n 1 ;"),
        ] {
            assert_eq!(api(&edit(from, to)), base, "{from:?} -> {to:?}");
        }
    }

    /// Every other edit moves it: directives (every conditional branch),
    /// initializers of every kind, constructor initializer lists,
    /// annotations, typedefs, default values, signatures and modifiers,
    /// enum constants, extension type bodies, bodies that use `super`,
    /// and the language version comment.
    #[test]
    fn api_edits_move_the_signature() {
        let base = api(BASE);
        for (from, to) in [
            ("library base;", "library other;"),
            ("import 'dart:async';", "import 'dart:io';"),
            ("'a_io.dart'", "'a_web.dart'"),
            ("dart.library.io", "dart.library.html"),
            ("as a show A;", "as a show A, C;"),
            ("hide B;", "hide B, C;"),
            ("part 'c.dart';", "part 'd.dart';"),
            ("@Deprecated('x')", "@Deprecated('y')"),
            ("void Function(int value)", "void Function(String value)"),
            ("const top = 1;", "const top = 2;"),
            ("compute(1);", "compute(2);"),
            ("int typedInit = 2;", "int typedInit = 3;"),
            ("{ return 3; }", "{ return 4; }"),
            ("[int y = 4]", "[int y = 5]"),
            ("int compute(int x", "num compute(int x"),
            ("Future<void> later() async {", "Future<void> later() {"),
            ("assert(sides > 0)", "assert(sides > 1)"),
            ("= 'shape';", "= 'square';"),
            ("static int count = 0;", "static int count = 1;"),
            ("abstract class Shape", "abstract base class Shape"),
            ("{ super.toString(); }", "{ super.hashCode; }"),
            ("{ super.describe(); }", "{ super.area(); }"),
            ("red, green;", "red, green, blue;"),
            ("{ return value * 2; }", "{ return value * 3; }"),
            ("int twice()", "num twice()"),
        ] {
            assert_ne!(api(&edit(from, to)), base, "{from:?} -> {to:?}");
        }
        assert_ne!(api(&format!("// @dart=3.5\n{BASE}")), base, "@dart");
        // The package's language version is a leg too.
        let versioned = facts(BASE, Some(LanguageVersion::new(3, 5))).expect("parses");
        assert_ne!(versioned.api, base, "the package language version");
    }

    /// The directive URIs: every string of every directive, by kind.
    #[test]
    fn directives_list_every_uri() {
        let facts = facts(BASE, None).expect("parses");
        assert_eq!(
            facts.uris,
            vec![
                (Edge::Import, "dart:async".to_owned()),
                (Edge::Import, "a.dart".to_owned()),
                (Edge::Import, "a_io.dart".to_owned()),
                (Edge::Export, "b.dart".to_owned()),
                (Edge::Part, "c.dart".to_owned()),
            ]
        );
        assert!(!facts.part);
        let part = super::facts("part of 'base.dart';\nint x = 1;\n", None).expect("parses");
        assert!(part.part);
        assert_eq!(part.uris, vec![(Edge::PartOf, "base.dart".to_owned())]);
        let named = super::facts("part of base.lib;\n", None).expect("parses");
        assert!(named.part && named.uris.is_empty());
        assert_eq!(named.name.as_deref(), Some("base.lib"));
        assert_eq!(facts.name.as_deref(), Some("base"));
    }

    /// Files the signature does not understand have no facts.
    #[test]
    fn unparsable_files_have_no_facts() {
        for source in [
            "int f( {",
            "import 'a$b.dart';",
            "import r'a.dart';",
            "import 'a' 'b.dart';",
            "class A { void m() { } ",
            "var s = \"unterminated;",
        ] {
            assert!(facts(source, None).is_none(), "{source:?}");
        }
    }
}
