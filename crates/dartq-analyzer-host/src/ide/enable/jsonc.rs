//! Text-level edits of one top-level key in a JSONC file (VS Code's
//! `settings.json`): comments, key order, indentation and every other
//! member stay byte for byte. A file this scanner cannot place the key in
//! with certainty is an error, never a guess.

use std::ops::Range;

/// One member of the file's top-level object.
#[derive(Debug)]
struct Member {
    key: String,
    key_start: usize,
    value: Range<usize>,
    /// The `,` that follows the member, when there is one.
    comma: Option<usize>,
}

struct Object {
    open: usize,
    close: usize,
    members: Vec<Member>,
}

struct Scan<'a> {
    text: &'a str,
    at: usize,
}

impl Scan<'_> {
    fn byte(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    /// Whitespace, a byte-order mark and comments.
    fn trivia(&mut self) -> Result<(), String> {
        loop {
            let rest = &self.text[self.at..];
            if let Some(after) = rest.strip_prefix('\u{feff}') {
                self.at += rest.len() - after.len();
            } else if rest.starts_with("//") {
                self.at += rest.find('\n').unwrap_or(rest.len());
            } else if let Some(body) = rest.strip_prefix("/*") {
                let end = body.find("*/").ok_or("a comment is not closed")?;
                self.at += end + 4;
            } else if rest.starts_with(|c: char| c.is_whitespace()) {
                self.at += rest.chars().next().map_or(1, char::len_utf8);
            } else {
                return Ok(());
            }
        }
    }

    fn string(&mut self) -> Result<Range<usize>, String> {
        let start = self.at;
        self.at += 1;
        loop {
            match self.byte() {
                None => return Err("a string is not closed".into()),
                Some(b'\\') => self.at += 2,
                Some(b'"') => {
                    self.at += 1;
                    return Ok(start..self.at);
                }
                Some(_) => self.at += 1,
            }
        }
    }

    /// One value: a string, a nested object or array, or a bare literal.
    fn value(&mut self) -> Result<(), String> {
        match self.byte() {
            Some(b'"') => self.string().map(drop),
            Some(b'{' | b'[') => {
                let mut open = Vec::new();
                loop {
                    self.trivia()?;
                    match self.byte() {
                        None => return Err("a value is not closed".into()),
                        Some(b'"') => {
                            self.string()?;
                            continue;
                        }
                        Some(byte @ (b'{' | b'[')) => open.push(byte),
                        Some(close @ (b'}' | b']')) => {
                            let expected = if close == b'}' { b'{' } else { b'[' };
                            if open.pop() != Some(expected) {
                                return Err("brackets do not match".into());
                            }
                        }
                        Some(_) => {}
                    }
                    // One whole character: a non-ASCII one is never split.
                    self.at += self.text[self.at..]
                        .chars()
                        .next()
                        .map_or(1, char::len_utf8);
                    if open.is_empty() {
                        return Ok(());
                    }
                }
            }
            _ => {
                let start = self.at;
                while let Some(c) = self.text[self.at..].chars().next() {
                    if matches!(c, ',' | '}' | ']' | '/') || c.is_whitespace() {
                        break;
                    }
                    self.at += c.len_utf8();
                }
                if self.at == start {
                    Err("a member has no value".into())
                } else {
                    Ok(())
                }
            }
        }
    }
}

fn parse(text: &str) -> Result<Object, String> {
    let mut scan = Scan { text, at: 0 };
    scan.trivia()?;
    if scan.byte() != Some(b'{') {
        return Err("the file is not a JSON object".into());
    }
    let open = scan.at;
    scan.at += 1;
    let mut members: Vec<Member> = Vec::new();
    let close = loop {
        scan.trivia()?;
        match scan.byte() {
            Some(b'}') => break scan.at,
            Some(b'"') => {
                let key_span = scan.string()?;
                let key = serde_json::from_str(&text[key_span.clone()])
                    .map_err(|_| "a key is not a valid string")?;
                scan.trivia()?;
                if scan.byte() != Some(b':') {
                    return Err("a key is not followed by `:`".into());
                }
                scan.at += 1;
                scan.trivia()?;
                let start = scan.at;
                scan.value()?;
                members.push(Member {
                    key,
                    key_start: key_span.start,
                    value: start..scan.at,
                    comma: None,
                });
                scan.trivia()?;
                match scan.byte() {
                    Some(b',') => {
                        members.last_mut().expect("just pushed").comma = Some(scan.at);
                        scan.at += 1;
                    }
                    Some(b'}') => {}
                    _ => return Err("members are not separated by `,`".into()),
                }
            }
            _ => return Err("the top-level object is malformed".into()),
        }
    };
    scan.at += 1;
    scan.trivia()?;
    if scan.at != text.len() {
        return Err("there is content after the top-level object".into());
    }
    Ok(Object {
        open,
        close,
        members,
    })
}

/// The one member named `key`; two of them is an error.
fn find<'a>(object: &'a Object, key: &str) -> Result<Option<(usize, &'a Member)>, String> {
    let mut hits = object
        .members
        .iter()
        .enumerate()
        .filter(|(_, member)| member.key == key);
    let first = hits.next();
    if hits.next().is_some() {
        return Err(format!("`{key}` appears twice"));
    }
    Ok(first)
}

/// The raw text of `key`'s value, `None` when the object has no such key.
pub(super) fn get<'a>(text: &'a str, key: &str) -> Result<Option<&'a str>, String> {
    let object = parse(text)?;
    Ok(find(&object, key)?.map(|(_, member)| &text[member.value.clone()]))
}

fn newline(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// The member's own leading whitespace when its key starts its line.
fn line_indent(text: &str, key_start: usize) -> Option<&str> {
    let line = text[..key_start].rfind('\n').map_or(0, |at| at + 1);
    let prefix = &text[line..key_start];
    prefix
        .chars()
        .all(|c| c == ' ' || c == '\t')
        .then_some(prefix)
}

/// `text` with `key` set to the raw JSON `value`: the old value replaced
/// in place, or a new member after the last one (before a trailing
/// comma, which then follows it).
pub(super) fn set(text: &str, key: &str, value: &str) -> Result<String, String> {
    let object = parse(text)?;
    let literal_key = serde_json::to_string(key).expect("a string serializes");
    if let Some((_, member)) = find(&object, key)? {
        let range = member.value.clone();
        return Ok(format!(
            "{}{value}{}",
            &text[..range.start],
            &text[range.end..]
        ));
    }
    let nl = newline(text);
    let indent = object
        .members
        .last()
        .and_then(|member| line_indent(text, member.key_start))
        .unwrap_or("  ");
    let member = format!("{indent}{literal_key}: {value}");
    Ok(match object.members.last() {
        // `}` on a line of its own: the member goes on the line before it,
        // and a comma right after the last value, so a comment that ends
        // the last member's line stays on it.
        Some(last) if last.comma.is_none() && line_indent(text, object.close).is_some() => {
            let at = last.value.end;
            let line = text[..object.close].rfind('\n').map_or(0, |line| line + 1);
            if line <= at {
                format!("{},{nl}{member}{}", &text[..at], &text[at..])
            } else {
                format!(
                    "{},{}{member}{nl}{}",
                    &text[..at],
                    &text[at..line],
                    &text[line..]
                )
            }
        }
        Some(last) => {
            let at = last.value.end;
            format!("{},{nl}{member}{}", &text[..at], &text[at..])
        }
        None if text[object.open + 1..object.close].trim().is_empty() => format!(
            "{}{nl}{member}{nl}{}",
            &text[..=object.open],
            &text[object.close..]
        ),
        None => format!(
            "{}{nl}{member}{}",
            &text[..=object.open],
            &text[object.open + 1..]
        ),
    })
}

/// `text` without `key`'s member (and its line, when it has the line to
/// itself), or `None` when the key is absent. The comma the removal
/// leaves dangling on the member before it goes too, so a member that
/// [`set`] appended is taken out byte for byte.
pub(super) fn remove(text: &str, key: &str) -> Result<Option<String>, String> {
    let object = parse(text)?;
    let Some((at, member)) = find(&object, key)? else {
        return Ok(None);
    };
    let own_line = line_indent(text, member.key_start).is_some();
    let mut start = member.key_start;
    let mut end = member.comma.map_or(member.value.end, |comma| comma + 1);
    if own_line {
        start = text[..start].rfind('\n').map_or(0, |line| line + 1);
        let rest = &text[end..];
        let blank = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        if rest[blank..].starts_with("\r\n") {
            end += blank + 2;
        } else if rest[blank..].starts_with('\n') {
            end += blank + 1;
        } else if let Some(before) = text[..start].strip_suffix('\n') {
            // The object closes on the member's line: the line break
            // before the member goes instead.
            start = before.strip_suffix('\r').unwrap_or(before).len();
        }
    }
    let mut out = format!("{}{}", &text[..start], &text[end..]);
    if member.comma.is_none()
        && let Some(comma) = at
            .checked_sub(1)
            .and_then(|previous| object.members[previous].comma)
    {
        out.remove(comma);
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "dart.analyzerPath";
    const VALUE: &str = r#""/h/.dartq/ide/trampoline.dart""#;

    fn round_trip(text: &str) {
        let set = set(text, KEY, VALUE).expect("sets");
        assert_eq!(get(&set, KEY).expect("parses"), Some(VALUE), "{set}");
        let back = remove(&set, KEY).expect("parses").expect("present");
        assert_eq!(back, text, "removing what was set restores the file");
    }

    #[test]
    fn a_new_member_goes_after_the_last_and_comes_out_exactly() {
        round_trip("{\n  \"editor.fontSize\": 14\n}\n");
        round_trip("{\n\t\"a\": [1, {\"b\": 2}],\n\t\"c\": \"x,}\"\n}");
        round_trip("{\r\n  \"a\": 1\r\n}\r\n");
        round_trip("// my settings\n{\n  // font\n  \"a\": 1, /* two */\n  \"b\": 2\n}\n");
    }

    #[test]
    fn a_trailing_comma_stays_after_the_new_member() {
        let text = "{\n  \"a\": 1,\n}\n";
        let set = set(text, KEY, VALUE).expect("sets");
        assert_eq!(set, format!("{{\n  \"a\": 1,\n  \"{KEY}\": {VALUE},\n}}\n"));
        round_trip(text);
    }

    #[test]
    fn an_empty_object_gets_the_member() {
        for text in ["{}", "{\n}\n", "  {  }\n"] {
            let set = set(text, KEY, VALUE).expect("sets");
            assert_eq!(get(&set, KEY).expect("parses"), Some(VALUE), "{set}");
        }
        assert_eq!(
            set("{}", KEY, VALUE).expect("sets"),
            format!("{{\n  \"{KEY}\": {VALUE}\n}}")
        );
        let commented = "{\n  // nothing yet\n}\n";
        let set = set(commented, KEY, VALUE).expect("sets");
        assert_eq!(
            set,
            format!("{{\n  \"{KEY}\": {VALUE}\n  // nothing yet\n}}\n")
        );
    }

    #[test]
    fn an_existing_value_is_replaced_in_place() {
        let text = format!("{{\n  \"a\": 1,\n  \"{KEY}\": \"/old\" , // mine\n  \"b\": 2\n}}\n");
        assert_eq!(get(&text, KEY).expect("parses"), Some("\"/old\""));
        let set = set(&text, KEY, VALUE).expect("sets");
        assert_eq!(
            set,
            format!("{{\n  \"a\": 1,\n  \"{KEY}\": {VALUE} , // mine\n  \"b\": 2\n}}\n")
        );
        let back = super::set(&set, KEY, "\"/old\"").expect("sets");
        assert_eq!(back, text);
        // A non-string old value is carried as raw text too.
        let null = format!("{{\"{KEY}\": null}}");
        assert_eq!(get(&null, KEY).expect("parses"), Some("null"));
    }

    #[test]
    fn removal_takes_the_key_alone_and_keeps_the_rest() {
        let text = format!("{{\n  \"{KEY}\": {VALUE},\n  \"a\": 1\n}}\n");
        assert_eq!(
            remove(&text, KEY).expect("parses"),
            Some("{\n  \"a\": 1\n}\n".to_owned())
        );
        let only = format!("{{\n  \"{KEY}\": {VALUE}\n}}\n");
        assert_eq!(
            remove(&only, KEY).expect("parses"),
            Some("{\n}\n".to_owned())
        );
        assert_eq!(remove("{\"a\": 1}", KEY).expect("parses"), None);
    }

    #[test]
    fn a_file_that_cannot_be_placed_is_refused() {
        for text in [
            "[1, 2]",
            "{\"a\": 1",
            "{\"a\": 1 \"b\": 2}",
            "{\"a\" 1}",
            "{\"a\": }",
            "{\"a\": \"open}",
            "{\"a\": 1} {\"b\": 2}",
            "{\"a\": 1 /* open }",
            "not json",
        ] {
            assert!(set(text, KEY, VALUE).is_err(), "{text}");
        }
        let twice = format!("{{\"{KEY}\": 1, \"{KEY}\": 2}}");
        assert!(get(&twice, KEY).is_err());
    }

    #[test]
    fn keys_may_be_escaped_and_a_bom_is_trivia() {
        let text = "\u{feff}{\"dart\\u002EanalyzerPath\": \"/x\"}";
        assert_eq!(get(text, KEY).expect("parses"), Some("\"/x\""));
    }

    #[test]
    fn a_comment_ending_the_last_line_stays_on_it() {
        let text = "{\n  \"a\": 1 // one\n}\n";
        let set = set(text, KEY, VALUE).expect("sets");
        assert_eq!(
            set,
            format!("{{\n  \"a\": 1, // one\n  \"{KEY}\": {VALUE}\n}}\n")
        );
        round_trip(text);
        round_trip("{\n  \"a\": 1\n  // end of settings\n}\n");
        round_trip("{\r\n  \"a\": 1 /* x */\r\n}");
    }

    #[test]
    fn real_world_shapes_round_trip() {
        round_trip(
            "{\n    \"[dart]\": {\n        \"editor.formatOnSave\": true,\n        \"dart.analyzerPath\": \"nested\"\n    },\n    \"workbench.colorTheme\": \"Ünïcode ✓\"\n}\n",
        );
        round_trip("{\"a\":1}");
        round_trip("{\n\t\"a\": [\n\t\t\"x\", // why\n\t],\n}\n");
        round_trip("{\n  \"a\": \"quote \\\" and // not a comment\"\n}\n");
        // The nested key is not the top-level one.
        assert_eq!(
            get("{\"[dart]\": {\"dart.analyzerPath\": 1}}", KEY).expect("parses"),
            None
        );
    }

    #[test]
    fn non_ascii_and_mismatched_brackets_are_errors_not_panics() {
        for text in [
            "{\"a\": [ü]}",
            "{\"a\": é}",
            "{\"a\": [\"\\é\"]}",
            "{\"a\": \"\\",
        ] {
            let _ = set(text, KEY, VALUE);
        }
        for text in ["{\"a\": [1}, \"b\": 2]}", "{\"a\": {\"b\": 1]}"] {
            assert!(set(text, KEY, VALUE).is_err(), "{text}");
        }
    }
}
