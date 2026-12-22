//! LSP diagnostics back into `analysis.errors` rows, losslessly or not at
//! all.
//!
//! The language server builds each published `Diagnostic` from the very
//! `AnalysisError` the classic protocol pushes (`LspNotificationManager.
//! sendAnalysisErrors` → `pluginToDiagnostic`, `lsp/mapping.dart`), and
//! drops three of its facts on the way:
//!
//! * **offset and length.** The range is the error's own 1-based
//!   `startLine`/`startColumn`/`endLine`/`endColumn` minus one
//!   (`locationToRange`), each computed by `LineInfo.getLocation` over
//!   the analyzed content. `getLocation` is inverted exactly by
//!   `lineStart(line) + column` over the same content, so the offsets come
//!   back from the content the server analyzed — which the caller proves
//!   is the bytes it hands in. A position that does not round-trip
//!   (a column past its line's end) proves the content differs, and the
//!   row is refused. Context messages are ranged by the same function
//!   over their own file's `LineInfo` (`server.getLineInfo`), and invert
//!   the same way.
//! * **type.** Learned per SDK version from the rows the resident
//!   server pushes ([`Learner`]): a code that has only ever carried one
//!   type has that type. An unseen code, or one seen with several, is
//!   refused.
//! * **correction.** The message is `problem + "\n" + correction` when
//!   the correction is non-null. No `\n` means no correction. With a
//!   `\n`, the first one splits problem from correction only when this
//!   code's problem was never seen with a newline of its own and was seen
//!   with a correction; otherwise the split is ambiguous and the row is
//!   refused.
//!
//! The documentation URL is `codeDescription.href` (the client declared
//! `codeDescriptionSupport`, so a null URL is the absence of the key).
//! Any `data` member is a shape this mapping never produces and refuses.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::text::LineInfo;
use crate::report::{ContextMessage, Location, Row};

/// What the resident server's rows have shown about one code.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeFacts {
    pub types: Vec<String>,
    pub correction_seen: bool,
    pub no_correction_seen: bool,
    pub problem_newline_seen: bool,
}

/// Codes more than one diagnostic type reports under one name: a table
/// that saw only one of them would rebuild the other with the wrong
/// `type`, so these never rebuild. Read off every `diagnostic.g.dart` of
/// analyzer 10.1.0 through 14.8.0 (two `name:`s with two
/// `DiagnosticType`s each), plus the analyzer code a lint rule shares its
/// name with (`unnecessary_final`, LINT beside the analyzer's own).
const SHARED_NAMES: &[&str] = &[
    "multiple_combinators",
    "record_literal_one_positional_no_trailing_comma",
    "unnecessary_final",
];

/// `code → facts`, one table per SDK version.
pub type Codes = BTreeMap<String, CodeFacts>;

/// `<ide>/codes/<sdk version>.json`.
pub(crate) fn codes_path(version: &str) -> PathBuf {
    super::root().join("codes").join(format!("{version}.json"))
}

pub(crate) fn load(version: &str) -> Codes {
    std::fs::read(codes_path(version))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Folds `row` into `codes`; whether anything was new.
fn learn_row(codes: &mut Codes, row: &Row) -> bool {
    let mut new = false;
    let facts = match codes.get_mut(row.code.as_str()) {
        Some(facts) => facts,
        None => {
            new = true;
            codes.entry(row.code.clone()).or_default()
        }
    };
    if !facts.types.contains(&row.kind) {
        facts.types.push(row.kind.clone());
        facts.types.sort();
        new = true;
    }
    let seen = if row.correction.is_some() {
        &mut facts.correction_seen
    } else {
        &mut facts.no_correction_seen
    };
    new |= !std::mem::replace(seen, true);
    if row.message.contains('\n') {
        new |= !std::mem::replace(&mut facts.problem_newline_seen, true);
    }
    new
}

/// Folds `from` into `into`; whether anything was new.
fn merge(into: &mut Codes, from: &Codes) -> bool {
    let mut new = false;
    for (code, facts) in from {
        let mine = into.entry(code.clone()).or_default();
        let before = mine.clone();
        for kind in &facts.types {
            if !mine.types.contains(kind) {
                mine.types.push(kind.clone());
            }
        }
        mine.types.sort();
        mine.correction_seen |= facts.correction_seen;
        mine.no_correction_seen |= facts.no_correction_seen;
        mine.problem_newline_seen |= facts.problem_newline_seen;
        new |= *mine != before;
    }
    new
}

/// The resident server's side of the table: every pushed row is folded
/// in on the stdout reader (a map lookup per row), and a change is
/// written by a background thread — the answer path never waits on the
/// file. The file is read, merged and replaced under an exclusive lock,
/// so two daemons of one SDK never lose each other's facts: a lost fact
/// could turn an ambiguous split into a wrong one.
#[derive(Default)]
pub(crate) struct Learner {
    version: Option<String>,
    shared: Arc<Mutex<Pending>>,
}

#[derive(Default)]
struct Pending {
    codes: Codes,
    dirty: bool,
    writing: bool,
}

impl Learner {
    /// Turns learning on for the server's SDK version.
    pub(crate) fn arm(&mut self, version: String) {
        self.version = Some(version);
    }

    pub(crate) fn learn(&self, rows: &[Row]) {
        let Some(version) = &self.version else {
            return;
        };
        let mut pending = self.shared.lock();
        let mut new = false;
        for row in rows {
            new |= learn_row(&mut pending.codes, row);
        }
        if !new {
            return;
        }
        pending.dirty = true;
        if pending.writing {
            return;
        }
        pending.writing = true;
        drop(pending);
        let shared = Arc::clone(&self.shared);
        let version = version.clone();
        let spawned = std::thread::Builder::new()
            .name("dartq-ide-codes".into())
            .spawn(move || {
                loop {
                    let snapshot = {
                        let mut pending = shared.lock();
                        if !pending.dirty {
                            pending.writing = false;
                            return;
                        }
                        pending.dirty = false;
                        pending.codes.clone()
                    };
                    let _ = store(&version, &snapshot);
                }
            });
        if spawned.is_err() {
            self.shared.lock().writing = false;
        }
    }
}

/// Merges `codes` into the version's file under its lock.
fn store(version: &str, codes: &Codes) -> std::io::Result<()> {
    let path = codes_path(version);
    let dir = path.parent().expect("a file has a parent");
    super::private_dir(dir)?;
    let lock = std::fs::File::create(dir.join(format!("{version}.lock")))?;
    lock.lock()?;
    let mut merged = load(version);
    if !merge(&mut merged, codes) {
        return Ok(());
    }
    let tmp = dir.join(format!(".{version}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(&merged).expect("codes serialize"))?;
    std::fs::rename(&tmp, &path)
}

/// The path of a `file:` URI, strictly: no host, no query or fragment,
/// valid percent escapes decoding to UTF-8 — and none to `/` or NUL,
/// which Dart's `Uri.toFilePath` refuses inside a segment.
pub(crate) fn path_of_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    if !rest.starts_with('/') || rest.contains(['?', '#']) {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = rest.get(i + 1..i + 3)?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            if byte == b'/' || byte == 0 {
                return None;
            }
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok().map(PathBuf::from)
}

/// The analyzed content's line starts of one file, by path.
pub(crate) type Lines<'a> = dyn FnMut(&Path) -> Option<Arc<LineInfo>> + 'a;

/// One diagnostic of `file` as the row the classic protocol pushed, or
/// why it cannot be rebuilt without guessing.
pub(crate) fn rebuild(
    file: &Arc<str>,
    diagnostic: &Value,
    codes: &Codes,
    lines: &mut Lines<'_>,
) -> Result<Row, String> {
    if diagnostic.get("data").is_some() {
        return Err("a diagnostic carries data".into());
    }
    let code = diagnostic["code"]
        .as_str()
        .ok_or("a diagnostic without a string code")?;
    let severity = match diagnostic["severity"].as_u64() {
        Some(1) => "ERROR",
        Some(2) => "WARNING",
        Some(3) => "INFO",
        _ => return Err(format!("{code}: no error/warning/info severity")),
    };
    if SHARED_NAMES.contains(&code) {
        return Err(format!("{code}: a name several diagnostic types share"));
    }
    let facts = codes
        .get(code)
        .ok_or_else(|| format!("{code}: never seen from the resident server"))?;
    let [kind] = facts.types.as_slice() else {
        return Err(format!("{code}: seen with {} types", facts.types.len()));
    };
    let text = diagnostic["message"]
        .as_str()
        .ok_or_else(|| format!("{code}: no message"))?;
    // The server appends `"\n" + correction` when there is one: past one
    // newline, which one joins the two is a guess.
    let (message, correction) = match text.split_once('\n') {
        None => (text.to_owned(), None),
        Some((_, rest)) if rest.contains('\n') => {
            return Err(format!("{code}: the message has more than one newline"));
        }
        Some(_) if facts.problem_newline_seen || !facts.correction_seen => {
            return Err(format!("{code}: the message's newline is ambiguous"));
        }
        Some((problem, correction)) => (problem.to_owned(), Some(correction.to_owned())),
    };
    let main = lines(Path::new(&**file)).ok_or_else(|| format!("{file}: no content"))?;
    let location = locate(file, &diagnostic["range"], &main)
        .ok_or_else(|| format!("{code}: its range does not fit {file}"))?;
    let url = match diagnostic.get("codeDescription") {
        None => None,
        Some(description) => Some(
            description["href"]
                .as_str()
                .ok_or_else(|| format!("{code}: a codeDescription without href"))?
                .to_owned(),
        ),
    };
    let mut context_messages = Vec::new();
    for related in diagnostic
        .get("relatedInformation")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let uri = related["location"]["uri"]
            .as_str()
            .ok_or_else(|| format!("{code}: related information without a uri"))?;
        let path = path_of_uri(uri).ok_or_else(|| format!("{code}: unreadable uri {uri}"))?;
        let at: Arc<str> = path.to_str().expect("decoded from UTF-8").into();
        let lines = if at == *file {
            Arc::clone(&main)
        } else {
            lines(&path).ok_or_else(|| format!("{}: no content", path.display()))?
        };
        let location = locate(&at, &related["location"]["range"], &lines)
            .ok_or_else(|| format!("{code}: a related range does not fit {at}"))?;
        context_messages.push(ContextMessage {
            message: related["message"]
                .as_str()
                .ok_or_else(|| format!("{code}: related information without a message"))?
                .to_owned(),
            location,
        });
    }
    Ok(Row {
        severity: severity.into(),
        kind: kind.clone(),
        location,
        message,
        correction,
        code: code.into(),
        url,
        context_messages,
    })
}

/// A range back to its location over the content's line starts: both
/// positions must be exactly what `getLocation` makes of their offsets.
fn locate(file: &Arc<str>, range: &Value, lines: &LineInfo) -> Option<Location> {
    let position = |end: &str| -> Option<(u32, u32, u32)> {
        let line = u32::try_from(range[end]["line"].as_u64()?).ok()?;
        let character = u32::try_from(range[end]["character"].as_u64()?).ok()?;
        let offset = lines.offset(line, character)?;
        (lines.location(offset) == (line, character)).then_some((offset, line, character))
    };
    let (start, start_line, start_column) = position("start")?;
    let (end, end_line, end_column) = position("end")?;
    Some(Location {
        file: Arc::clone(file),
        offset: start,
        length: end.checked_sub(start)?,
        start_line: Some(start_line + 1),
        start_column: Some(start_column + 1),
        end_line: Some(end_line + 1),
        end_column: Some(end_column + 1),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::report::parse_envelope;

    /// The fixture of the design's experiment: `dart analyze --format=json`
    /// over it (the oracle), and what the 3.12 language server published
    /// for the same file — every row must rebuild field for field.
    const A_DART: &str = include_str!("testdata/a.dart");
    const ORACLE: &str = include_str!("testdata/oracle.json");
    const PUBLISHED: &str = include_str!("testdata/published.json");
    const FILE: &str = "/fx/lib/a.dart";

    fn oracle() -> Vec<Row> {
        parse_envelope(ORACLE.trim()).expect("the oracle envelope")
    }

    fn learned(rows: &[Row]) -> Codes {
        let mut codes = Codes::new();
        for row in rows {
            learn_row(&mut codes, row);
        }
        codes
    }

    fn content(path: &Path) -> Option<Arc<LineInfo>> {
        (path == Path::new(FILE))
            .then(|| Arc::new(LineInfo::of(&A_DART.encode_utf16().collect::<Vec<_>>())))
    }

    fn published() -> Vec<Value> {
        serde_json::from_str(PUBLISHED).expect("published diagnostics")
    }

    #[test]
    fn the_experiments_rows_rebuild_exactly() {
        let oracle = oracle();
        let codes = learned(&oracle);
        let file: Arc<str> = FILE.into();
        let mut rebuilt: Vec<Row> = published()
            .iter()
            .map(|diagnostic| rebuild(&file, diagnostic, &codes, &mut content).expect("rebuilds"))
            .filter(|row| crate::report::kept(FILE, row))
            .collect();
        let mut expected = oracle;
        let key = |row: &Row| (row.location.offset, row.code.clone());
        rebuilt.sort_by_key(key);
        expected.sort_by_key(key);
        assert_eq!(rebuilt.len(), 8);
        assert_eq!(rebuilt, expected);
    }

    fn base() -> Value {
        json!({"range": {"start": {"line": 0, "character": 0},
                         "end": {"line": 0, "character": 6}},
               "severity": 1, "code": "c", "source": "dart", "message": "problem"})
    }

    fn facts(types: &[&str], correction: bool, newline: bool) -> Codes {
        Codes::from([(
            "c".to_owned(),
            CodeFacts {
                types: types.iter().map(|kind| (*kind).to_owned()).collect(),
                correction_seen: correction,
                no_correction_seen: true,
                problem_newline_seen: newline,
            },
        )])
    }

    fn try_rebuild(diagnostic: &Value, codes: &Codes) -> Result<Row, String> {
        let file: Arc<str> = FILE.into();
        rebuild(&file, diagnostic, codes, &mut content)
    }

    #[test]
    fn every_ambiguity_refuses() {
        let one = facts(&["LINT"], true, false);
        let row = try_rebuild(&base(), &one).expect("plain");
        assert_eq!(
            (row.kind.as_str(), row.correction, row.location.length),
            ("LINT", None, 6)
        );

        let mut split = base();
        split["message"] = json!("problem\nfix it");
        let row = try_rebuild(&split, &one).expect("splits at the newline");
        assert_eq!(row.message, "problem");
        assert_eq!(row.correction.as_deref(), Some("fix it"));
        let mut twice = base();
        twice["message"] = json!("problem\nfix it\nreally");
        assert!(try_rebuild(&twice, &one).is_err(), "two newlines");
        let mut empty = base();
        empty["message"] = json!("problem\n");
        assert_eq!(
            try_rebuild(&empty, &one)
                .expect("empty correction")
                .correction
                .as_deref(),
            Some("")
        );

        assert!(
            try_rebuild(&split, &facts(&["LINT"], true, true)).is_err(),
            "problem newline"
        );
        assert!(
            try_rebuild(&split, &facts(&["LINT"], false, false)).is_err(),
            "no correction seen"
        );
        assert!(try_rebuild(&base(), &Codes::new()).is_err(), "unknown code");
        for shared in SHARED_NAMES {
            let mut named = base();
            named["code"] = json!(shared);
            let mut seen = facts(&["SYNTACTIC_ERROR"], true, false);
            let facts = seen.remove("c").expect("facts");
            let codes = Codes::from([((*shared).to_owned(), facts)]);
            assert!(
                try_rebuild(&named, &codes).is_err(),
                "{shared}: a shared name"
            );
        }
        assert!(
            try_rebuild(&base(), &facts(&["HINT", "LINT"], true, false)).is_err(),
            "two types"
        );
        for severity in [json!(4), json!(null)] {
            let mut odd = base();
            odd["severity"] = severity;
            assert!(try_rebuild(&odd, &one).is_err(), "severity");
        }
        let mut data = base();
        data["data"] = json!({});
        assert!(try_rebuild(&data, &one).is_err(), "data");
        let mut past = base();
        past["range"]["end"]["character"] = json!(400);
        assert!(try_rebuild(&past, &one).is_err(), "a column past its line");
        let mut inverted = base();
        inverted["range"]["start"]["character"] = json!(7);
        inverted["range"]["end"]["character"] = json!(1);
        assert!(try_rebuild(&inverted, &one).is_err(), "inverted");
        let mut elsewhere = base();
        elsewhere["relatedInformation"] = json!([{"location": {"uri": "file:///gone.dart",
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}},
            "message": "m"}]);
        assert!(
            try_rebuild(&elsewhere, &one).is_err(),
            "unreadable context file"
        );
    }

    #[test]
    fn learning_folds_types_corrections_and_newlines() {
        let mut rows = oracle();
        let mut codes = learned(&rows);
        assert!(!learn_row(&mut codes, &rows[0]), "nothing new");
        rows[0].kind = "OTHER".into();
        rows[0].message.push('\n');
        assert!(learn_row(&mut codes, &rows[0]));
        let facts = &codes[&rows[0].code];
        assert_eq!(facts.types.len(), 2);
        assert!(facts.problem_newline_seen);
        let mut into = Codes::new();
        assert!(merge(&mut into, &codes));
        assert!(!merge(&mut into, &codes));
        assert_eq!(into, codes);
    }

    #[test]
    fn file_uris_decode_strictly() {
        assert_eq!(
            path_of_uri("file:///a%20b/c.dart"),
            Some(PathBuf::from("/a b/c.dart"))
        );
        assert_eq!(path_of_uri("file://host/a"), None);
        assert_eq!(path_of_uri("file:///a%zz"), None);
        assert_eq!(path_of_uri("untitled:1"), None);
        assert_eq!(path_of_uri("file:///a%2Fb"), None);
        assert_eq!(path_of_uri("file:///a%00"), None);
        assert_eq!(path_of_uri("file:///a?b"), None);
        assert_eq!(path_of_uri("file:///a#b"), None);
    }
}
