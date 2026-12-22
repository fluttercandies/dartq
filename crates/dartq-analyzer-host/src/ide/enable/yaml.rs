//! The one `ide.enabled` key of `dartq.yaml`, edited at the text level so
//! every comment and every other section of the user's file stays put.

/// The current `ide.enabled`, or `None` when the key is absent or the
/// text does not parse.
pub(super) fn get(text: &str) -> Option<bool> {
    let value: serde_yaml::Value = serde_yaml::from_str(text).ok()?;
    value.get("ide")?.get("enabled")?.as_bool()
}

/// `text` with `ide.enabled` set to `value`. A file whose `ide` entry is
/// not a block mapping (`ide: {..}`, `ide: 3`) is an error: the edit would
/// have to guess.
pub(super) fn set(text: &str, value: bool) -> Result<String, String> {
    let word = if value { "true" } else { "false" };
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let Some(head) = lines.iter().position(|line| line.starts_with("ide:")) else {
        let mut out = text.to_owned();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(nl);
        }
        out.push_str(&format!("ide:{nl}  enabled: {word}{nl}"));
        return Ok(out);
    };
    let after = lines[head]["ide:".len()..].trim();
    if !after.is_empty() && !after.starts_with('#') {
        return Err("`ide` is not a block mapping; set `ide.enabled` by hand".into());
    }
    let mut child_indent: Option<String> = None;
    for at in head + 1..lines.len() {
        let line = &lines[at];
        let body = line.trim_start_matches([' ', '\t']);
        if body.trim().is_empty() || body.starts_with('#') {
            continue;
        }
        let indent = &line[..line.len() - body.len()];
        if indent.is_empty() {
            break;
        }
        let child = child_indent.get_or_insert_with(|| indent.to_owned());
        if indent != child.as_str() {
            continue;
        }
        if let Some(rest) = body.strip_prefix("enabled:") {
            let rest = rest.trim_start_matches([' ', '\t']);
            let token = rest
                .find(|c: char| c.is_whitespace() || c == '#')
                .unwrap_or(rest.len());
            lines[at] = format!("{indent}enabled: {word}{}", &rest[token..]);
            return Ok(lines.concat());
        }
    }
    let indent = child_indent.unwrap_or_else(|| "  ".to_owned());
    if !lines[head].ends_with('\n') {
        lines[head].push_str(nl);
    }
    lines.insert(head + 1, format!("{indent}enabled: {word}{nl}"));
    Ok(lines.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_section_is_appended() {
        assert_eq!(set("", true).expect("sets"), "ide:\n  enabled: true\n");
        assert_eq!(
            set("version: 1\nmemory:\n  max_concurrent: 2 # two\n", true).expect("sets"),
            "version: 1\nmemory:\n  max_concurrent: 2 # two\nide:\n  enabled: true\n"
        );
        assert_eq!(
            set("version: 1", true).expect("sets"),
            "version: 1\nide:\n  enabled: true\n"
        );
    }

    #[test]
    fn an_existing_value_flips_and_keeps_its_comment() {
        let text = "version: 1\nide:\n  # the switch\n  enabled: false # off\n  other: 1\ncache:\n  size_limit_gib: 8\n";
        assert_eq!(get(text), Some(false));
        let on = set(text, true).expect("sets");
        assert_eq!(
            on,
            "version: 1\nide:\n  # the switch\n  enabled: true # off\n  other: 1\ncache:\n  size_limit_gib: 8\n"
        );
        assert_eq!(get(&on), Some(true));
        assert_eq!(set(&on, false).expect("sets"), text);
    }

    #[test]
    fn a_section_without_the_key_gets_it_first() {
        let text = "ide:\n    other: 1\nmemory:\n  limit_mib: 1\n";
        assert_eq!(
            set(text, true).expect("sets"),
            "ide:\n    enabled: true\n    other: 1\nmemory:\n  limit_mib: 1\n"
        );
        assert_eq!(
            set("ide: # soon\nmemory:\n  limit_mib: 1\n", true).expect("sets"),
            "ide: # soon\n  enabled: true\nmemory:\n  limit_mib: 1\n"
        );
        assert_eq!(set("ide:", true).expect("sets"), "ide:\n  enabled: true\n");
    }

    #[test]
    fn a_nested_enabled_is_not_the_key() {
        let text = "ide:\n  other:\n    enabled: false\n";
        assert_eq!(
            set(text, true).expect("sets"),
            "ide:\n  enabled: true\n  other:\n    enabled: false\n"
        );
    }

    #[test]
    fn a_flow_section_is_refused() {
        assert!(set("ide: {enabled: false}\n", true).is_err());
        assert!(set("ide: 3\n", true).is_err());
    }
}
