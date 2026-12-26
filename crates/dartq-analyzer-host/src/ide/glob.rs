//! The analyzer's `analyzer: exclude:` globs, evaluated as Dart 3.12's
//! analyzer evaluates them: `ContextLocatorImpl._getExcludedGlobs` turns
//! each entry into a `LocatedGlob` relative to its options file's folder
//! (plus the entry without a trailing `/**`), and `ContextRootImpl.
//! _isExcluded` / `LocatedGlob.matches` test a resource's path relative to
//! that folder with `Glob.matches` — `package:glob` 2.1.3, the version the
//! SDK pins (`tools_rev` in `DEPS`): the pattern parsed by its `Parser`
//! into nodes whose `_toRegExp` forms an anchored, case-sensitive regular
//! expression (POSIX context). This is a backtracking matcher over the
//! same nodes, so a pattern means here exactly what it means there.
//!
//! The 3.12 rule of `proxy::analyzed_yet_excluded` reads these (on 3.13
//! IDE exclusions do not reach the server's contexts at all, so the rule
//! there only refuses more than it must), and so does the plugin model's
//! walk (`sidecar::admit`), which skips the folders `ContextLocator.
//! _createContextRootsIn` skips — `_getExcludedGlobs` and `LocatedGlob`
//! are unchanged in 3.13.

/// One parsed glob, or `None` for a pattern the analyzer would not read
/// as one (a parse error, an absolute pattern: neither is proven here).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Glob(Vec<Node>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    Literal(Vec<char>),
    /// `*`: `[^/]*`.
    Star,
    /// `**`: `(?!^(?:\.\./|/))[^]*` — anything, but not a leading `../` or
    /// `/` (never present in the normalized relative paths matched here).
    DoubleStar,
    /// `?`: `[^/]`.
    AnyChar,
    /// `[...]`: never matches `/`.
    Range {
        ranges: Vec<(char, char)>,
        negated: bool,
    },
    /// `{a,b}`.
    Options(Vec<Vec<Node>>),
}

impl Glob {
    pub(crate) fn parse(pattern: &str) -> Option<Self> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut parser = Parser {
            chars: &chars,
            at: 0,
        };
        let nodes = parser.sequence(false)?;
        if parser.at != chars.len() {
            return None;
        }
        // `SequenceNode.canMatchRelative`: the first node decides.
        if let Some(Node::Literal(text)) = nodes.first()
            && text.first() == Some(&'/')
        {
            return None;
        }
        Some(Self(nodes))
    }

    /// `Glob.matches` of a normalized relative POSIX path.
    pub(crate) fn matches(&self, path: &str) -> bool {
        let chars: Vec<char> = path.chars().collect();
        matches(&self.0, &chars, 0, &|end| end == chars.len())
    }
}

/// The globs `_getExcludedGlobs` makes of one `exclude:` entry:
/// `posix.joinAll(posix.split(entry))`, and the same without a trailing
/// `**` component when there are more.
pub(crate) fn excluded_globs(entry: &str) -> Vec<Option<Glob>> {
    let absolute = entry.starts_with('/');
    let mut parts: Vec<&str> = entry.split('/').filter(|part| !part.is_empty()).collect();
    let join = |parts: &[&str]| {
        let joined = parts.join("/");
        if absolute {
            format!("/{joined}")
        } else {
            joined
        }
    };
    let mut globs = vec![Glob::parse(&join(&parts))];
    if parts.len() > 1 && parts.last() == Some(&"**") {
        parts.pop();
        globs.push(Glob::parse(&join(&parts)));
    }
    globs
}

fn matches(nodes: &[Node], s: &[char], i: usize, rest: &dyn Fn(usize) -> bool) -> bool {
    let Some((node, tail)) = nodes.split_first() else {
        return rest(i);
    };
    let next = |j: usize| matches(tail, s, j, rest);
    match node {
        Node::Literal(text) => s[i..].starts_with(text) && next(i + text.len()),
        Node::Star => {
            let mut j = i;
            loop {
                if next(j) {
                    return true;
                }
                if j == s.len() || s[j] == '/' {
                    return false;
                }
                j += 1;
            }
        }
        Node::DoubleStar => {
            if i == 0 && (s.starts_with(&['.', '.', '/']) || s.first() == Some(&'/')) {
                return false;
            }
            (i..=s.len()).any(next)
        }
        Node::AnyChar => s.get(i).is_some_and(|c| *c != '/') && next(i + 1),
        Node::Range { ranges, negated } => {
            s.get(i).is_some_and(|c| {
                let inside = ranges.iter().any(|(lo, hi)| lo <= c && c <= hi);
                *c != '/' && inside != *negated
            }) && next(i + 1)
        }
        Node::Options(options) => options.iter().any(|option| matches(option, s, i, &next)),
    }
}

/// `package:glob`'s `Parser`.
struct Parser<'a> {
    chars: &'a [char],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn scan(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn sequence(&mut self, in_options: bool) -> Option<Vec<Node>> {
        if self.peek().is_none() {
            return None;
        }
        let mut nodes = Vec::new();
        while self.peek().is_some() {
            if in_options && matches!(self.peek(), Some(',' | '}')) {
                break;
            }
            nodes.push(self.node(in_options)?);
        }
        Some(nodes)
    }

    fn node(&mut self, in_options: bool) -> Option<Node> {
        if self.scan('*') {
            return Some(if self.scan('*') {
                Node::DoubleStar
            } else {
                Node::Star
            });
        }
        if self.scan('?') {
            return Some(Node::AnyChar);
        }
        if self.scan('[') {
            return self.range();
        }
        if self.scan('{') {
            if self.peek() == Some('}') {
                return None;
            }
            let mut options = vec![self.sequence(true)?];
            while self.scan(',') {
                options.push(self.sequence(true)?);
            }
            // Single-option blocks are an error.
            if options.len() == 1 || !self.scan('}') {
                return None;
            }
            return Some(Node::Options(options));
        }
        self.literal(in_options)
    }

    fn range(&mut self) -> Option<Node> {
        if self.peek() == Some(']') {
            return None;
        }
        let negated = self.scan('!') || self.scan('^');
        let read = |parser: &mut Self| {
            let c = parser.peek()?;
            parser.at += 1;
            (negated || c != '/').then_some(c)
        };
        let mut ranges = Vec::new();
        while !self.scan(']') {
            self.scan('\\');
            let lo = read(self)?;
            if self.scan('-') {
                if self.peek() == Some(']') {
                    ranges.push((lo, lo));
                    ranges.push(('-', '-'));
                    continue;
                }
                self.scan('\\');
                let hi = read(self)?;
                if hi < lo {
                    return None;
                }
                ranges.push((lo, hi));
            } else {
                ranges.push((lo, lo));
            }
        }
        Some(Node::Range { ranges, negated })
    }

    fn literal(&mut self, in_options: bool) -> Option<Node> {
        let plain = |c: char| {
            !matches!(c, '*' | '{' | '[' | '?' | '\\' | '}' | ']' | '(' | ')')
                && !(in_options && c == ',')
        };
        let mut text = Vec::new();
        loop {
            while let Some(c) = self.peek().filter(|c| plain(*c)) {
                text.push(c);
                self.at += 1;
            }
            if !self.scan('\\') {
                break;
            }
            text.push(self.peek()?);
            self.at += 1;
        }
        if matches!(self.peek(), Some(']' | '(' | ')')) || (!in_options && self.peek() == Some('}'))
        {
            return None;
        }
        Some(Node::Literal(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob(pattern: &str) -> Glob {
        Glob::parse(pattern).expect("a glob")
    }

    /// `package:glob` 2.1.3's meaning, case by case: `**` spans
    /// components but `**/x` needs a `/` before `x`, `*` and `?` stop at
    /// `/`, ranges and options as there.
    #[test]
    fn globs_match_as_package_glob() {
        let build = glob("**/build/**");
        assert!(build.matches("app/build/ios/a.dart"));
        assert!(build.matches("a/b/build/x"));
        assert!(
            !build.matches("build/ios/a.dart"),
            "a leading build has no / before it"
        );
        assert!(!build.matches("app/building/a.dart"));
        let generated = glob("*.g.dart");
        assert!(generated.matches("a.g.dart"));
        assert!(!generated.matches("lib/a.g.dart"), "* stops at /");
        let freezed = glob("**/*.freezed.dart");
        assert!(freezed.matches("lib/src/a.freezed.dart"));
        assert!(!freezed.matches("a.freezed.dart"));
        let lib = glob("lib/**.dart");
        assert!(lib.matches("lib/a/b.dart"));
        assert!(glob("lib/?.dart").matches("lib/a.dart"));
        assert!(!glob("lib/?.dart").matches("lib//.dart"));
        let range = glob("gen[0-9]/[!x]*");
        assert!(range.matches("gen3/a"));
        assert!(!range.matches("gen3/x"));
        assert!(!range.matches("genx/a"));
        let options = glob("{lib,test}/gen/**");
        assert!(options.matches("test/gen/a.dart"));
        assert!(!options.matches("bin/gen/a.dart"));
        assert!(glob("a\\*b").matches("a*b"));
        for bad in ["{a}", "[]", "a]b", "(x)", "a}b", "/abs/**", "[z-a]", "[/]"] {
            assert_eq!(Glob::parse(bad), None, "{bad}");
        }
    }

    /// An entry becomes its glob and, ending in `/**`, the glob of the
    /// folder itself too; separators are rejoined as `posix.split` does.
    #[test]
    fn entries_become_the_analyzers_globs() {
        let globs: Vec<Glob> = excluded_globs("build//**").into_iter().flatten().collect();
        assert_eq!(globs.len(), 2);
        assert!(globs[0].matches("build/a.dart"));
        assert!(globs[1].matches("build"));
        assert_eq!(excluded_globs("**").len(), 1);
        assert_eq!(excluded_globs("/abs/x"), vec![None]);
    }
}
