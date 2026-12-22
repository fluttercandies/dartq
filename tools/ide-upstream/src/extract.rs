//! A declaration's source by its path of names, over `dartq-scanner`'s
//! token table: comments and layout never reach a token, so the joined
//! lexemes are the declaration's normalized form.
//!
//! A declaration is split off at its own level by the first `;` or body
//! `}` outside any group: `=` and `=>` start an expression that only a
//! `;` ends (a `{` there is a literal or a block), except `=` inside a
//! constructor's initializer list (after `) :`). A name path `A/b` is the
//! top-level class-like `A`, then its member `b`; constructors are named
//! as written (`A`, `A.named`), operators `operator==`. Getter and setter
//! of one name, and any other repeats, are taken together in source order.

use std::ops::Range;

use dartq_scanner::{Keyword, KeywordStyle, ScanConfig, TokenKind, TokenTable};

pub struct Scanned<'s> {
    source: &'s str,
    tokens: TokenTable,
}

/// One declaration's token span, inclusive.
#[derive(Clone, Copy)]
struct Decl {
    first: usize,
    last: usize,
}

impl<'s> Scanned<'s> {
    pub fn new(source: &'s str) -> Self {
        let mut files = dartq_source::FileTable::new();
        let file = files.intern(std::path::Path::new("upstream.dart"));
        let config = ScanConfig {
            enable_triple_shift: true,
            enable_augmentations: false,
        };
        let tokens = dartq_scanner::scan(source, config, file).tokens;
        Self { source, tokens }
    }

    /// The raw source and the normalized text of every declaration the
    /// path names, joined; `None` when one segment names nothing.
    pub fn symbol(&self, path: &str) -> Option<(String, String)> {
        // One scope to start with: the whole file.
        let mut scopes: Vec<_> = std::iter::once(0..self.tokens.len() - 1).collect();
        let mut found = Vec::new();
        let mut class = None;
        for (depth, name) in path.split('/').enumerate() {
            let last = depth + 1 == path.split('/').count();
            found = scopes
                .iter()
                .flat_map(|scope| self.decls(scope.clone()))
                .filter(|decl| self.name(*decl, class).as_deref() == Some(name))
                .collect();
            if found.is_empty() {
                return None;
            }
            if !last {
                scopes = found.iter().filter_map(|decl| self.body(*decl)).collect();
                class = Some(name);
            }
        }
        let raw = found
            .iter()
            .map(|decl| {
                let start = self.tokens.as_slice()[decl.first].byte_range().start;
                let end = self.tokens.as_slice()[decl.last].byte_range().end;
                &self.source[start..end]
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let normal = found
            .iter()
            .map(|decl| self.normal(decl.first..decl.last + 1))
            .collect::<Vec<_>>()
            .join(" ");
        Some((raw, normal))
    }

    /// The token lexemes of `range`, space-joined.
    pub fn normal(&self, range: Range<usize>) -> String {
        range
            .map(|index| self.tokens.lexeme(self.source, index))
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn all(&self) -> String {
        self.normal(0..self.tokens.len() - 1)
    }

    fn kind(&self, index: usize) -> TokenKind {
        self.tokens.as_slice()[index].kind
    }

    /// The index past a group opened at `index`, or `None` when the token
    /// opens none this splitter jumps (`<` may be a comparison).
    fn skip(&self, index: usize) -> Option<usize> {
        match self.kind(index) {
            TokenKind::OpenCurly
            | TokenKind::OpenParen
            | TokenKind::OpenSquare
            | TokenKind::StringInterpolationExpression => Some(
                self.tokens
                    .matching_end(index)
                    .map_or(index + 1, |end| end + 1),
            ),
            _ => None,
        }
    }

    fn decls(&self, scope: Range<usize>) -> Vec<Decl> {
        let mut decls = Vec::new();
        let (mut first, mut index) = (scope.start, scope.start);
        let (mut expression, mut initializers) = (false, false);
        while index < scope.end {
            let kind = self.kind(index);
            let end = match kind {
                TokenKind::Semicolon => Some(index),
                TokenKind::OpenCurly
                    if !expression && (!initializers || self.ends_expression(index - 1)) =>
                {
                    Some(self.tokens.matching_end(index).unwrap_or(scope.end - 1))
                }
                _ => None,
            };
            if let Some(last) = end {
                if last >= first {
                    decls.push(Decl { first, last });
                }
                index = last + 1;
                first = index;
                (expression, initializers) = (false, false);
                continue;
            }
            match kind {
                TokenKind::Colon
                    if index > first && self.kind(index - 1) == TokenKind::CloseParen =>
                {
                    initializers = true;
                }
                TokenKind::Eq if !initializers => expression = true,
                TokenKind::Function => (expression, initializers) = (true, false),
                _ => {}
            }
            index = self.skip(index).unwrap_or(index + 1);
        }
        decls
    }

    /// Whether the token can end an expression: in an initializer list a
    /// `{` after one opens the body, after anything else a literal.
    fn ends_expression(&self, index: usize) -> bool {
        matches!(
            self.kind(index),
            TokenKind::Identifier
                | TokenKind::Keyword(_)
                | TokenKind::Int
                | TokenKind::Double
                | TokenKind::Hexadecimal
                | TokenKind::String
                | TokenKind::CloseParen
                | TokenKind::CloseSquare
                | TokenKind::CloseCurly
                | TokenKind::Gt
        )
    }

    /// The tokens inside a class-like declaration's body.
    fn body(&self, decl: Decl) -> Option<Range<usize>> {
        (self.kind(decl.last) == TokenKind::CloseCurly).then_some(())?;
        let open = (decl.first..decl.last)
            .rev()
            .find(|&index| self.tokens.matching_end(index) == Some(decl.last))?;
        Some(open + 1..decl.last)
    }

    fn is_name(&self, index: usize) -> bool {
        match self.kind(index) {
            TokenKind::Identifier => true,
            TokenKind::Keyword(keyword) => keyword.style() != KeywordStyle::Reserved,
            _ => false,
        }
    }

    /// A declaration's name; `class` names the enclosing class, which a
    /// `new(` / `new name(` constructor (Dart 3.13's declaring syntax) is
    /// named after: `Class`, `Class.name`.
    fn name(&self, decl: Decl, class: Option<&str>) -> Option<String> {
        // The header: up to the body, the expression or the end.
        let mut header = Vec::new();
        let mut index = decl.first;
        while index <= decl.last {
            match self.kind(index) {
                TokenKind::OpenCurly
                | TokenKind::Eq
                | TokenKind::Function
                | TokenKind::Semicolon => break,
                TokenKind::Colon if self.kind(index - 1) == TokenKind::CloseParen => break,
                _ => {}
            }
            header.push(index);
            index = self.skip(index).unwrap_or(index + 1);
        }
        let lexeme = |index: usize| self.tokens.lexeme(self.source, index).to_owned();
        // Annotations are not the declaration: `@a.b(..)` drops whole.
        let mut at = 0;
        while at + 1 < header.len() && self.kind(header[at]) == TokenKind::At {
            at += 2;
            while at + 1 < header.len()
                && self.kind(header[at]) == TokenKind::Period
                && self.is_name(header[at + 1])
            {
                at += 2;
            }
            if at < header.len() && self.kind(header[at]) == TokenKind::OpenParen {
                at += 1;
            }
        }
        let header = &header[at..];
        let class_like = header.iter().position(|&index| {
            matches!(
                self.kind(index),
                TokenKind::Keyword(
                    Keyword::Class
                        | Keyword::Enum
                        | Keyword::Mixin
                        | Keyword::Extension
                        | Keyword::Typedef
                )
            )
        });
        if let Some(at) = class_like {
            let rest = &header[at + 1..];
            let mut names = rest.iter().filter(|&&index| self.is_name(index));
            let first = *names.next()?;
            if lexeme(first) == "type"
                && let Some(&next) = names.next()
            {
                return Some(lexeme(next));
            }
            return Some(lexeme(first));
        }
        // The parameter list: a `(` after a name or type parameters (a
        // record type's `(` follows `<`, `,` or nothing; `Function(` is a
        // function type).
        let call = header.iter().position(|&index| {
            self.kind(index) == TokenKind::OpenParen
                && index > 0
                && self.kind(index - 1) != TokenKind::Keyword(Keyword::Function)
                && (self.is_name(index - 1)
                    || matches!(
                        self.kind(index - 1),
                        TokenKind::Gt | TokenKind::GtGt | TokenKind::Keyword(Keyword::New)
                    )
                    || (index > 1 && self.kind(index - 2) == TokenKind::Keyword(Keyword::Operator)))
        });
        if let Some(at) = call {
            let mut back = at.checked_sub(1)?;
            // Type parameters: `name<T extends X<Y>>(`.
            if matches!(self.kind(header[back]), TokenKind::Gt | TokenKind::GtGt) {
                let mut depth = 0i32;
                loop {
                    depth += match self.kind(header[back]) {
                        TokenKind::Gt => 1,
                        TokenKind::GtGt => 2,
                        TokenKind::Lt => -1,
                        _ => 0,
                    };
                    if depth == 0 {
                        break;
                    }
                    back = back.checked_sub(1)?;
                }
                back = back.checked_sub(1)?;
            }
            let token = header[back];
            let new = TokenKind::Keyword(Keyword::New);
            if let Some(class) = class {
                if self.kind(token) == new {
                    return Some(class.to_owned());
                }
                if back > 0 && self.kind(header[back - 1]) == new {
                    return Some(format!("{class}.{}", lexeme(token)));
                }
                if back > 1
                    && self.kind(header[back - 1]) == TokenKind::Period
                    && self.kind(header[back - 2]) == new
                {
                    return Some(format!("{class}.{}", lexeme(token)));
                }
            }
            if back > 0 && self.kind(header[back - 1]) == TokenKind::Keyword(Keyword::Operator) {
                return Some(format!("operator{}", lexeme(token)));
            }
            if !self.is_name(token) {
                return None;
            }
            if back >= 2
                && self.kind(header[back - 1]) == TokenKind::Period
                && self.is_name(header[back - 2])
            {
                return Some(format!("{}.{}", lexeme(header[back - 2]), lexeme(token)));
            }
            return Some(lexeme(token));
        }
        header
            .iter()
            .rev()
            .find(|&&index| self.is_name(index))
            .map(|&index| lexeme(index))
    }
}

#[cfg(test)]
mod tests {
    use super::Scanned;

    const SOURCE: &str = r"
/// docs
@override
class A<T> extends B<T> with C {
  A(this.x) : y = 1, z = {} { body(); }
  A.named() : this(1);
  final int x;
  int get y => _y;
  set y(int v) { _y = v; }
  @override
  bool get isEmpty => false;
  @protected
  bool operator ==(Object other) => other is A && {1: 2}.isEmpty;
  Future<void> handle<R extends List<int>>(R r) async {
    var s = 'not } a brace ${r.length}';
  }
  void Function(int) callback = (i) {};
}
int top(String s) => s.length; // trailing
ErrorOr<({String content, List<int> edits})>
recordReturn(String old) { return 1; }
extension type E(int v) implements Object {}
class N {
  new(this.a);
  new named() : a = 1;
  new _(int b) : a = b;
}
";

    fn name_of(path: &str) -> String {
        Scanned::new(SOURCE).symbol(path).expect(path).1
    }

    #[test]
    fn members_are_found_by_path() {
        assert!(name_of("A/handle").starts_with("Future < void > handle"));
        assert!(name_of("A/handle").ends_with('}'));
        assert_eq!(
            name_of("A/A"),
            "A ( this . x ) : y = 1 , z = { } { body ( ) ; }"
        );
        assert_eq!(name_of("A/A.named"), "A . named ( ) : this ( 1 ) ;");
        assert_eq!(
            name_of("A/y"),
            "int get y => _y ; set y ( int v ) { _y = v ; }"
        );
        assert!(name_of("A/operator==").ends_with(". isEmpty ;"));
        assert_eq!(
            name_of("A/callback"),
            "void Function ( int ) callback = ( i ) { } ;"
        );
        assert_eq!(name_of("top"), "int top ( String s ) => s . length ;");
        assert!(name_of("E").starts_with("extension type E"));
        assert_eq!(
            name_of("A/isEmpty"),
            "@ override bool get isEmpty => false ;"
        );
        assert!(name_of("recordReturn").ends_with("{ return 1 ; }"));
        assert_eq!(name_of("N/N"), "new ( this . a ) ;");
        assert_eq!(name_of("N/N.named"), "new named ( ) : a = 1 ;");
        assert_eq!(name_of("N/N._"), "new _ ( int b ) : a = b ;");
        assert!(name_of("A").starts_with("@ override class A"));
        assert!(Scanned::new(SOURCE).symbol("A/missing").is_none());
    }
}
