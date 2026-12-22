//! Document text in the analyzer's own units: UTF-16 code units, lines
//! split the way the analyzer's `LineInfo.fromContent` splits them
//! (`\r\n`, `\n` and a lone `\r` each end a line).
//!
//! The IDE's open documents are tracked here exactly as the language
//! server applies them (`applyAndConvertEditsToServer`,
//! `lsp/source_edits.dart`): a ranged change resolves each position to
//! `lineStart(line) + character` — no clamping to the line's end — and
//! fails when the line does not exist or the resolved range is not
//! `0 <= start <= end <= length` (Dart's `replaceRange`); a rangeless
//! change replaces the whole text. Text is kept as UTF-16 so a position
//! that splits a surrogate pair applies the same way the server's Dart
//! string does. The classic protocol's overlays change by `SourceEdit`
//! offsets in the same units ([`apply_edits`]).

use serde_json::Value;

/// The line starts of one text, in UTF-16 code units.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LineInfo(Vec<u32>);

impl LineInfo {
    pub(crate) fn of(text: &[u16]) -> Self {
        let mut starts = vec![0];
        let mut i = 0;
        while i < text.len() {
            match text[i] {
                0x0D => {
                    if text.get(i + 1) == Some(&0x0A) {
                        i += 1;
                    }
                    starts.push(i as u32 + 1);
                }
                0x0A => starts.push(i as u32 + 1),
                _ => {}
            }
            i += 1;
        }
        Self(starts)
    }

    /// `lineStart(line) + character` — the server's `toOffset`; `None`
    /// when the line does not exist.
    pub(crate) fn offset(&self, line: u32, character: u32) -> Option<u32> {
        self.0
            .get(line as usize)
            .and_then(|start| start.checked_add(character))
    }

    /// The analyzer's `getLocation`, zero-based: the last line starting
    /// at or before `offset`, and the column within it.
    pub(crate) fn location(&self, offset: u32) -> (u32, u32) {
        let line = self.0.partition_point(|start| *start <= offset) - 1;
        (line as u32, offset - self.0[line])
    }
}

/// Decodes file bytes into the analyzer's units. `None` for bytes that
/// are not UTF-8 or start with a byte order mark: how the server decodes
/// those is not something this crate has proven, so no offset computed
/// from them is trusted.
pub(crate) fn decode(bytes: &[u8]) -> Option<Vec<u16>> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return None;
    }
    Some(std::str::from_utf8(bytes).ok()?.encode_utf16().collect())
}

/// Applies one `didChange` content-change list to `text`, all or
/// nothing: on any failure `text` is unchanged and the error names it.
pub(crate) fn apply(text: &mut Vec<u16>, changes: &[Value]) -> Result<(), String> {
    let mut edited = text.clone();
    for change in changes {
        let new: Vec<u16> = change["text"]
            .as_str()
            .ok_or("a content change without text")?
            .encode_utf16()
            .collect();
        let Some(range) = change.get("range") else {
            edited = new;
            continue;
        };
        let lines = LineInfo::of(&edited);
        let offset = |end: &str| -> Result<usize, String> {
            let position = &range[end];
            let line = position["line"].as_u64().ok_or("a position without line")?;
            let character = position["character"]
                .as_u64()
                .ok_or("a position without character")?;
            let (Ok(line), Ok(character)) = (u32::try_from(line), u32::try_from(character)) else {
                return Err("a position out of range".into());
            };
            lines
                .offset(line, character)
                .map(|offset| offset as usize)
                .ok_or_else(|| format!("line {line} does not exist"))
        };
        let (start, end) = (offset("start")?, offset("end")?);
        if start > end || end > edited.len() {
            return Err(format!(
                "range {start}..{end} outside a text of {}",
                edited.len()
            ));
        }
        edited.splice(start..end, new);
    }
    *text = edited;
    Ok(())
}

/// Applies one legacy `ChangeContentOverlay`'s `SourceEdit` list to
/// `text`, all or nothing, as the server's `SourceEdit.applySequence`
/// does (`applySequenceOfEdits`, `analyzer_plugin`): in list order, each
/// edit replacing `offset..offset + length` UTF-16 units of the text the
/// edits before it left, and failing — the server answers
/// `INVALID_OVERLAY_CHANGE` — on a negative offset or length or a range
/// past the end (`validateEdit`). The server's fast path for edits in
/// strictly descending, disjoint order is the same result: each edit
/// lies wholly before the one applied ahead of it.
pub(crate) fn apply_edits(text: &mut Vec<u16>, edits: &[Value]) -> Result<(), String> {
    let mut edited = text.clone();
    for edit in edits {
        let field = |name: &str| {
            edit[name]
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| format!("an edit without a valid {name}"))
        };
        let (offset, length) = (field("offset")?, field("length")?);
        let replacement = edit["replacement"]
            .as_str()
            .ok_or("an edit without replacement")?;
        let end = offset
            .checked_add(length)
            .filter(|end| *end <= edited.len())
            .ok_or_else(|| format!("edit {offset}+{length} outside a text of {}", edited.len()))?;
        edited.splice(offset..end, replacement.encode_utf16());
    }
    *text = edited;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn edit(sl: u32, sc: u32, el: u32, ec: u32, text: &str) -> Value {
        json!({"range": {"start": {"line": sl, "character": sc},
                         "end": {"line": el, "character": ec}}, "text": text})
    }

    fn applied(text: &str, changes: &[Value]) -> Result<String, String> {
        let mut doc = utf16(text);
        apply(&mut doc, changes)?;
        Ok(String::from_utf16(&doc).expect("valid UTF-16"))
    }

    /// Positions count UTF-16 code units: an emoji is two, a two-byte
    /// UTF-8 character one.
    #[test]
    fn edits_count_utf16_units() {
        assert_eq!(
            applied("é😀x\n", &[edit(0, 3, 0, 4, "y")]).as_deref(),
            Ok("é😀y\n")
        );
        assert_eq!(applied("😀", &[edit(0, 0, 0, 2, "")]).as_deref(), Ok(""));
    }

    /// A position between the halves of a surrogate pair applies like
    /// the server's Dart string: the edit lands between them.
    #[test]
    fn an_edit_may_split_a_surrogate_pair() {
        let mut doc = utf16("😀");
        apply(&mut doc, &[edit(0, 1, 0, 1, "a")]).expect("applies");
        assert_eq!(doc, [0xD83D, u16::from(b'a'), 0xDE00]);
    }

    /// `\r\n` is one line break, a lone `\r` another; a multi-line
    /// replacement spans them.
    #[test]
    fn edits_follow_the_analyzers_line_breaks() {
        assert_eq!(
            applied("a\r\nb\rc\nd", &[edit(1, 0, 2, 1, "X")]).as_deref(),
            Ok("a\r\nX\nd")
        );
        assert_eq!(
            applied("ab\ncd", &[edit(0, 1, 1, 1, "")]).as_deref(),
            Ok("ad")
        );
    }

    /// A character past the line's end is not clamped: it reaches into
    /// the following line, as the server's `lineStart + character` does.
    #[test]
    fn a_character_past_the_line_end_is_not_clamped() {
        assert_eq!(
            applied("ab\ncd", &[edit(0, 4, 0, 4, "!")]).as_deref(),
            Ok("ab\nc!d")
        );
    }

    /// Changes apply in order; a rangeless change replaces everything.
    #[test]
    fn changes_apply_in_order_and_full_text_replaces() {
        let changes = [json!({"text": "fresh\n"}), edit(1, 0, 1, 0, "tail")];
        assert_eq!(applied("old", &changes).as_deref(), Ok("fresh\ntail"));
    }

    /// A missing line or an inverted or overlong range fails the whole
    /// list and leaves the text as it was.
    #[test]
    fn a_bad_range_fails_without_partial_application() {
        let mut doc = utf16("ab");
        let before = doc.clone();
        assert!(apply(&mut doc, &[edit(0, 0, 0, 1, "x"), edit(5, 0, 5, 0, "y")]).is_err());
        assert_eq!(doc, before);
        assert!(apply(&mut doc, &[edit(0, 2, 0, 1, "")]).is_err());
        assert!(apply(&mut doc, &[edit(0, 3, 0, 3, "")]).is_err());
        assert!(apply(&mut doc, &[edit(0, 2, 0, 2, "!")]).is_ok());
    }

    fn source_edit(offset: i64, length: i64, replacement: &str) -> Value {
        json!({"offset": offset, "length": length, "replacement": replacement})
    }

    fn edited(text: &str, edits: &[Value]) -> Result<String, String> {
        let mut doc = utf16(text);
        apply_edits(&mut doc, edits)?;
        Ok(String::from_utf16(&doc).expect("valid UTF-16"))
    }

    /// Source edits apply in list order over the text the earlier ones
    /// left, in UTF-16 units; descending disjoint edits (the server's
    /// fast path) give the sequential result.
    #[test]
    fn source_edits_apply_in_sequence() {
        let ascending = [source_edit(0, 1, "AB"), source_edit(2, 1, "C")];
        assert_eq!(edited("abc", &ascending).as_deref(), Ok("ABCc"));
        let descending = [source_edit(2, 1, "Z"), source_edit(0, 1, "Y")];
        assert_eq!(edited("abc", &descending).as_deref(), Ok("YbZ"));
        assert_eq!(
            edited("é😀x", &[source_edit(1, 2, "")]).as_deref(),
            Ok("éx"),
            "an emoji is two units"
        );
        assert_eq!(edited("ab", &[]).as_deref(), Ok("ab"));
        assert_eq!(
            edited("ab", &[source_edit(2, 0, "!")]).as_deref(),
            Ok("ab!")
        );
    }

    /// A negative offset or length, a range past the end, or a malformed
    /// edit fails the whole list and leaves the text as it was.
    #[test]
    fn a_bad_source_edit_fails_without_partial_application() {
        let mut doc = utf16("ab");
        let before = doc.clone();
        for bad in [
            source_edit(-1, 0, ""),
            source_edit(0, -1, ""),
            source_edit(3, 0, ""),
            source_edit(1, 2, ""),
            json!({"offset": 0, "length": 0}),
        ] {
            assert!(
                apply_edits(&mut doc, &[source_edit(0, 1, "x"), bad.clone()]).is_err(),
                "{bad}"
            );
            assert_eq!(doc, before, "{bad}");
        }
    }

    /// Line starts and locations: `\r`, `\r\n`, emoji, the end of the
    /// text, and a trailing line break opening an empty last line.
    #[test]
    fn line_info_matches_the_analyzer() {
        let text = utf16("a\rb\r\n😀c\n");
        let lines = LineInfo::of(&text);
        assert_eq!(lines.0, [0, 2, 5, 9]);
        assert_eq!(lines.offset(2, 2), Some(7));
        assert_eq!(lines.location(7), (2, 2));
        assert_eq!(lines.location(9), (3, 0), "the end of the text");
        assert_eq!(lines.location(3), (1, 1), "the \\r of a \\r\\n");
        assert_eq!(lines.offset(4, 0), None);
        for offset in 0..=text.len() as u32 {
            let (line, column) = lines.location(offset);
            assert_eq!(lines.offset(line, column), Some(offset));
        }
    }

    /// A byte order mark or bytes that are not UTF-8 decode to nothing.
    #[test]
    fn decode_refuses_bom_and_invalid_utf8() {
        assert_eq!(decode(b"\xEF\xBB\xBFx"), None);
        assert_eq!(decode(b"\xFF"), None);
        assert_eq!(decode("😀".as_bytes()), Some(vec![0xD83D, 0xDE00]));
    }
}
