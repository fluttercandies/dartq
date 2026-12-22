//! The LSP shapes of the sidecar's plugin results, each a port of the
//! analysis server's own conversion of a plugin isolate's results
//! (`pkg/analysis_server/lib/src/lsp`) on the server's SDK line, so the
//! IDE gets what the stock server would have sent. Read off Dart 3.12.2
//! and 3.13.7, which agree on all of it but two points ([`Caps::of`]):
//! 3.13's `createWorkspaceEdit` prefers the standard snippet edit
//! (`workspaceEdit.snippetEditSupport`: `{range, snippet: {kind,
//! value}}`, `toSnippetTextEdits`) over the experimental one (`{range,
//! insertTextFormat, newText}`, 3.12's only, `toLegacySnippetTextEdits`
//! in 3.13), and each line has its own `DartAssistKind` table
//! (`assists-3.12.tsv`, `assists-3.13.tsv`, generated from that line's
//! `assist.dart`):
//!
//! * a plugin `AnalysisError` as an LSP `Diagnostic` — `mapping.dart`
//!   `pluginToDiagnostic` (and `locationToRange`, `getDiagnosticTags`,
//!   `pluginToDiagnosticRelatedInformation`, `pluginToDiagnosticSeverity`);
//! * plugin fixes and assists as code actions —
//!   `code_actions/plugins.dart` `PluginCodeActionsProducer`
//!   (`_convertFixes`, `_convertAssist`), `abstract_code_actions_producer
//!   .dart` `createCodeActionLiteral`, `mapping.dart`
//!   `createWorkspaceEdit` / `createPlainWorkspaceEdit` /
//!   `toWorkspaceEdit` / `toSnippetTextEdits`, `snippets.dart`;
//! * the merge with the server's own actions —
//!   `code_actions/code_action_computer.dart` `_computeActions` and
//!   `_CodeActionSorter`.
//!
//! The server's own actions arrive already sorted, their priorities
//! gone. What the merge needs of them is recovered without guessing:
//! every server fix has a priority above the plugin fixes' (the lowest
//! `DartFixKind` priority is 20, `fix.dart`; `PluginServer.
//! handleEditGetFixes` gives every plugin fix priority 1), and a server
//! assist's priority is its `DartAssistKind`'s (the line's table, read off
//! `assist.dart`), found by its kind.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use rustc_hash::FxHashMap as HashMap;
use serde_json::{Value, json};

use super::proxy::file_uri;
use super::text::LineInfo;

/// `DartAssistKind` kinds and priorities per verified SDK line.
const ASSISTS_3_12: &str = include_str!("assists-3.12.tsv");
const ASSISTS_3_13: &str = include_str!("assists-3.13.tsv");

/// Which line's server the conversions follow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Line {
    #[default]
    V3_12,
    V3_13,
}

impl Line {
    /// The line of a server at `version` (`(major, minor)`); the proxy
    /// refuses every line but these before any conversion runs.
    pub(super) fn of(version: (u32, u32)) -> Self {
        if version >= (3, 13) {
            Self::V3_13
        } else {
            Self::V3_12
        }
    }
}

fn assist_priority(line: Line, kind: &str) -> Option<i64> {
    fn table(text: &'static str) -> HashMap<&'static str, i64> {
        text.lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| {
                let (kind, priority) = line.split_once('\t')?;
                Some((kind, priority.trim().parse().ok()?))
            })
            .collect()
    }
    static V3_12: OnceLock<HashMap<&'static str, i64>> = OnceLock::new();
    static V3_13: OnceLock<HashMap<&'static str, i64>> = OnceLock::new();
    match line {
        Line::V3_12 => V3_12.get_or_init(|| table(ASSISTS_3_12)),
        Line::V3_13 => V3_13.get_or_init(|| table(ASSISTS_3_13)),
    }
    .get(kind)
    .copied()
}

/// What the server reads off the IDE's capabilities for these
/// conversions (`LspClientCapabilities`).
#[derive(Clone, Debug, Default)]
pub(super) struct Caps {
    /// `publishDiagnostics.tagSupport.valueSet`.
    tags: Vec<Value>,
    code_description: bool,
    /// `codeAction.codeActionLiteralSupport` present.
    pub literals: bool,
    /// Its `codeActionKind.valueSet`.
    kinds: Vec<String>,
    document_changes: bool,
    create: bool,
    /// `experimental.snippetTextEdit` (3.12's `experimentalSnippetTextEdit`,
    /// 3.13's `legacySnippetTextEdit`).
    legacy_snippets: bool,
    /// 3.13's `snippetTextEdit`: `workspace.workspaceEdit.snippetEditSupport`
    /// (3.12 reads no such capability).
    snippets: bool,
    line: Line,
}

impl Caps {
    pub(super) fn of(capabilities: &Value, line: Line) -> Self {
        let text = &capabilities["textDocument"];
        let diagnostics = &text["publishDiagnostics"];
        let literal = &text["codeAction"]["codeActionLiteralSupport"];
        let edit = &capabilities["workspace"]["workspaceEdit"];
        let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
        Self {
            tags: list(&diagnostics["tagSupport"]["valueSet"]),
            code_description: diagnostics["codeDescriptionSupport"] == true,
            literals: literal.is_object(),
            kinds: list(&literal["codeActionKind"]["valueSet"])
                .iter()
                .filter_map(|kind| kind.as_str().map(str::to_owned))
                .collect(),
            document_changes: edit["documentChanges"] == true,
            create: list(&edit["resourceOperations"])
                .iter()
                .any(|kind| kind == "create"),
            legacy_snippets: capabilities["experimental"]["snippetTextEdit"] == true,
            snippets: line == Line::V3_13 && edit["snippetEditSupport"] == true,
            line,
        }
    }
}

/// A file's line starts for a conversion, by path (`None`: unreadable).
pub(super) type Lines<'a> = dyn FnMut(&Path) -> Option<Arc<LineInfo>> + 'a;

fn position(line: u32, character: u32) -> Value {
    json!({"line": line, "character": character})
}

/// `toRange`: the offsets' zero-based positions.
fn range(lines: &LineInfo, offset: u32, length: u32) -> Value {
    let (start_line, start_char) = lines.location(offset);
    let (end_line, end_char) = lines.location(offset.saturating_add(length));
    json!({"start": position(start_line, start_char), "end": position(end_line, end_char)})
}

fn int(value: &Value) -> Option<u32> {
    value.as_i64().and_then(|n| u32::try_from(n).ok())
}

/// `pluginToDiagnostic`: one plugin `AnalysisError` as an LSP
/// `Diagnostic` under the client's tags and code-description support;
/// `None` when its range cannot be computed (the server would throw).
pub(super) fn diagnostic(error: &Value, caps: &Caps, lines: &mut Lines<'_>) -> Option<Value> {
    let location = &error["location"];
    // `locationToRange`: the 1-based line/column fields when all four
    // are present and not -1, else the offsets over the file's lines.
    let lc = [
        &location["startLine"],
        &location["startColumn"],
        &location["endLine"],
        &location["endColumn"],
    ];
    let span = match lc.map(|value| value.as_i64().filter(|n| *n >= 1)) {
        [Some(sl), Some(sc), Some(el), Some(ec)] => json!({
            "start": {"line": sl - 1, "character": sc - 1},
            "end": {"line": el - 1, "character": ec - 1},
        }),
        _ => {
            let file = Path::new(location["file"].as_str()?);
            range(
                &*lines(file)?,
                int(&location["offset"])?,
                int(&location["length"])?,
            )
        }
    };
    let mut message = error["message"].as_str()?.to_owned();
    if let Some(correction) = error["correction"].as_str() {
        message.push('\n');
        message.push_str(correction);
    }
    let severity = match error["severity"].as_str()? {
        "ERROR" => 1,
        "WARNING" => 2,
        _ => 3,
    };
    let code = error["code"].as_str()?;
    let mut diagnostic = json!({
        "range": span,
        "severity": severity,
        "code": code,
        "source": "dart",
        "message": message,
    });
    // `getDiagnosticTags` over `diagnosticTagsForErrorCode`.
    let tags: &[u64] = match code {
        "dead_code" => &[1],
        "deprecated_member_use"
        | "deprecated_member_use_from_same_package"
        | "deprecated_member_use_from_same_package_with_message"
        | "deprecated_member_use_with_message" => &[2],
        _ => &[],
    };
    let tags: Vec<u64> = tags
        .iter()
        .copied()
        .filter(|tag| caps.tags.iter().any(|supported| supported == tag))
        .collect();
    if !tags.is_empty() {
        diagnostic["tags"] = json!(tags);
    }
    if let Some(messages) = error["contextMessages"].as_array()
        && !messages.is_empty()
    {
        let related: Vec<Value> = messages
            .iter()
            .filter_map(|message| {
                let location = &message["location"];
                let file = location["file"].as_str()?;
                let lines = lines(Path::new(file))?;
                Some(json!({
                    "location": {
                        "uri": file_uri(Path::new(file)),
                        "range": range(&lines, int(&location["offset"])?, int(&location["length"])?),
                    },
                    "message": message["message"],
                }))
            })
            .collect();
        diagnostic["relatedInformation"] = Value::Array(related);
    }
    if caps.code_description
        && let Some(url) = error["url"].as_str()
    {
        diagnostic["codeDescription"] = json!({"href": url});
    }
    Some(diagnostic)
}

/// One `textDocument/codeAction` the sidecar answers alongside the
/// server: the document, its range resolved to the server's offsets, the
/// request's `only` filter, the document's lines as of the request.
pub(super) struct Ask {
    pub path: PathBuf,
    pub start: (u32, u32),
    pub only: Option<Vec<String>>,
    pub lines: Arc<LineInfo>,
    pub offset: u32,
    pub length: u32,
}

impl Ask {
    /// `CodeActionComputer.shouldIncludeAnyOfKind`.
    pub(super) fn any_of(&self, kind: &str) -> bool {
        self.only.as_ref().is_none_or(|only| {
            only.iter()
                .any(|wanted| wanted == kind || wanted.starts_with(&format!("{kind}.")))
        })
    }

    /// `CodeActionComputer.shouldIncludeKind`.
    fn includes(&self, kind: &str, caps: &Caps) -> bool {
        let matches = |wanted: &String| kind == wanted || kind.starts_with(&format!("{wanted}."));
        match &self.only {
            Some(only) => only.iter().any(matches),
            None => !caps.literals || caps.kinds.iter().any(matches),
        }
    }
}

/// `toCodeActionKind`.
fn action_kind(id: Option<&str>, fallback: &str) -> String {
    let Some(id) = id else {
        return fallback.to_owned();
    };
    let id = id
        .replace("dart.assist", "refactor")
        .replace("dart.fix", "quickfix")
        .replace("analysisOptions.assist", "refactor")
        .replace("analysisOptions.fix", "quickfix")
        .replace("pubspec.assist", "refactor")
        .replace("pubspec.fix", "quickfix");
    if id.starts_with("refactor") || id.starts_with("quickfix") {
        id
    } else {
        format!("{fallback}.{id}")
    }
}

/// What the edits of one action need of the session: each file's
/// versioned identifier (`getVersionedDocumentIdentifier`) and lines.
pub(super) struct Docs<'a> {
    pub version: &'a dyn Fn(&Path) -> Value,
    pub lines: &'a mut Lines<'a>,
}

/// `createCodeActionLiteral`.
fn literal(
    change: &Value,
    kind: String,
    logged: &str,
    ask: &Ask,
    caps: &Caps,
    docs: &mut Docs<'_>,
    diagnostic: Option<Value>,
) -> Value {
    json!({
        "title": change["message"],
        "kind": kind,
        "diagnostics": diagnostic.into_iter().collect::<Vec<_>>(),
        "command": {"title": "Log Action", "command": "dart.logAction",
                    "arguments": [{"action": logged}]},
        "edit": workspace_edit(change, ask, caps, docs),
    })
}

/// `createWorkspaceEdit` with snippets allowed, for the request's file.
fn workspace_edit(change: &Value, ask: &Ask, caps: &Caps, docs: &mut Docs<'_>) -> Value {
    let edits = change["edits"].as_array().cloned().unwrap_or_default();
    let single = match edits.as_slice() {
        [one] => Some(one),
        _ => None,
    };
    let snippet = (caps.legacy_snippets || caps.snippets)
        && caps.document_changes
        && single.is_some_and(|edit| {
            edit["fileStamp"] != -1
                && edit["file"].as_str().map(Path::new) == Some(ask.path.as_path())
                && edit["edits"].as_array().is_some_and(|list| list.len() == 1)
        })
        && (!change["selection"].is_null()
            || change["linkedEditGroups"]
                .as_array()
                .is_some_and(|groups| !groups.is_empty()));
    if !snippet {
        return plain_edit(&edits, ask, caps, docs);
    }
    let file_edit = single.expect("checked");
    let edit = &file_edit["edits"][0];
    let selection = (!change["selection"].is_null())
        .then(|| int(&change["selection"]["offset"]))
        .flatten();
    let groups = change["linkedEditGroups"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let offset = int(&edit["offset"]).unwrap_or(0);
    let length = int(&edit["length"]).unwrap_or(0);
    let replacement: Vec<u16> = edit["replacement"]
        .as_str()
        .unwrap_or_default()
        .encode_utf16()
        .collect();
    let text = snippet_text(
        &replacement,
        &ask.path,
        &groups,
        offset,
        selection,
        int(&change["selectionLength"]),
    );
    let span = range(&ask.lines, offset, length);
    // 3.13: `toSnippetTextEdits` when the client takes standard snippet
    // edits, else `toLegacySnippetTextEdits` (3.12's only shape).
    let edit = if caps.snippets {
        json!({"range": span, "snippet": {"kind": "snippet", "value": text}})
    } else {
        json!({"insertTextFormat": 2, "range": span, "newText": text})
    };
    json!({"documentChanges": [{
        "textDocument": (docs.version)(&ask.path),
        "edits": [edit],
    }]})
}

/// `createPlainWorkspaceEdit` → `toWorkspaceEdit`.
fn plain_edit(edits: &[Value], ask: &Ask, caps: &Caps, docs: &mut Docs<'_>) -> Value {
    let empty = Arc::new(LineInfo::of(&[]));
    let mut document_changes = Vec::new();
    let mut changes = serde_json::Map::new();
    for file_edit in edits {
        let file = PathBuf::from(file_edit["file"].as_str().unwrap_or_default());
        let new_file = file_edit["fileStamp"] == -1;
        let lines = if new_file {
            Arc::clone(&empty)
        } else if file == ask.path {
            Arc::clone(&ask.lines)
        } else {
            (docs.lines)(&file).unwrap_or_else(|| Arc::clone(&empty))
        };
        // `sortSourceEditsForLsp`: the list reversed.
        let text_edits: Vec<Value> = file_edit["edits"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .map(|edit| {
                json!({
                    "range": range(&lines, int(&edit["offset"]).unwrap_or(0), int(&edit["length"]).unwrap_or(0)),
                    "newText": edit["replacement"],
                })
            })
            .collect();
        let uri = file_uri(&file);
        if caps.document_changes {
            if caps.create && new_file {
                document_changes.push(json!({"kind": "create", "uri": uri}));
            }
            document_changes.push(json!({
                "textDocument": (docs.version)(&file),
                "edits": text_edits,
            }));
        } else {
            changes.insert(uri, Value::Array(text_edits));
        }
    }
    if caps.document_changes {
        json!({ "documentChanges": document_changes })
    } else {
        json!({ "changes": changes })
    }
}

struct Placeholder {
    offset: i64,
    length: i64,
    suggestions: Option<Vec<String>>,
    group: Option<usize>,
    last: bool,
}

/// `buildSnippetStringForEditGroups` (`_buildSnippetString` with no tab
/// stops): `text` is inserted at `edit_offset`, the groups' and the
/// selection's offsets are absolute.
fn snippet_text(
    text: &[u16],
    file: &Path,
    groups: &[Value],
    edit_offset: u32,
    selection: Option<u32>,
    selection_length: Option<u32>,
) -> String {
    let mut placeholders = Vec::new();
    if let Some(selection) = selection {
        placeholders.push(Placeholder {
            offset: i64::from(selection) - i64::from(edit_offset),
            length: i64::from(selection_length.unwrap_or(0)),
            suggestions: None,
            group: None,
            last: true,
        });
    }
    for (index, group) in groups.iter().enumerate() {
        let suggestions: Vec<String> = group["suggestions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|suggestion| suggestion["value"].as_str().map(str::to_owned))
            .collect();
        let last = selection.is_none() && groups.len() == 1 && suggestions.len() <= 1;
        let length = i64::from(int(&group["length"]).unwrap_or(0));
        for position in group["positions"].as_array().into_iter().flatten() {
            if position["file"].as_str().map(Path::new) != Some(file) {
                continue;
            }
            placeholders.push(Placeholder {
                offset: i64::from(int(&position["offset"]).unwrap_or(0)) - i64::from(edit_offset),
                length,
                suggestions: Some(suggestions.clone()),
                group: Some(index),
                last,
            });
        }
    }
    let len = text.len() as i64;
    placeholders.retain(|p| p.offset >= 0 && p.offset + p.length <= len);
    if !groups.is_empty() {
        placeholders.sort_by_key(|p| p.offset);
    }
    let mut builder = Snippet::default();
    let mut numbers: HashMap<usize, u32> = HashMap::default();
    let mut at = 0usize;
    let piece = |from: usize, to: usize| String::from_utf16_lossy(&text[from..to.max(from)]);
    for p in &placeholders {
        let (start, end) = (p.offset as usize, (p.offset + p.length) as usize);
        builder.text(&piece(at, start));
        let mut number = if p.last {
            Some(0)
        } else {
            p.group.and_then(|group| numbers.get(&group).copied())
        };
        let inner = piece(start, end);
        number = Some(match &p.suggestions {
            None => builder.placeholder(&inner, number),
            Some(suggestions) => {
                let mut choices: Vec<String> = Vec::new();
                for choice in std::iter::once(&inner)
                    .filter(|inner| !inner.is_empty())
                    .chain(suggestions)
                {
                    if !choices.contains(choice) {
                        choices.push(choice.clone());
                    }
                }
                builder.choice(&choices, number)
            }
        });
        at = at.max(end);
        if let (Some(group), Some(number)) = (p.group, number) {
            numbers.insert(group, number);
        }
    }
    builder.text(&piece(at, text.len()));
    builder.out
}

/// `SnippetBuilder`.
struct Snippet {
    out: String,
    next: u32,
}

impl Default for Snippet {
    fn default() -> Self {
        Self {
            out: String::new(),
            next: 1,
        }
    }
}

impl Snippet {
    fn escape(text: &str, special: &[char]) -> String {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            if special.contains(&c) {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }

    fn number(&mut self, number: Option<u32>) -> u32 {
        let number = number.unwrap_or(self.next);
        self.next = self.next.max(number + 1);
        number
    }

    fn text(&mut self, text: &str) {
        self.out.push_str(&Self::escape(text, &['$', '\\']));
    }

    fn tab_stop(&mut self, number: Option<u32>) -> u32 {
        let number = self.number(number);
        self.out.push_str(&format!("${number}"));
        number
    }

    fn placeholder(&mut self, text: &str, number: Option<u32>) -> u32 {
        if text.is_empty() {
            return self.tab_stop(number);
        }
        let number = self.number(number);
        let escaped = Self::escape(text, &['$', '}', '\\']);
        self.out.push_str(&format!("${{{number}:{escaped}}}"));
        number
    }

    fn choice(&mut self, choices: &[String], number: Option<u32>) -> u32 {
        if choices.len() <= 1 {
            return self.placeholder(choices.first().map_or("", String::as_str), number);
        }
        let number = self.number(number.filter(|number| *number != 0));
        let escaped: Vec<String> = choices
            .iter()
            .map(|choice| Self::escape(choice, &['\\', '|', ',']))
            .collect();
        self.out
            .push_str(&format!("${{{number}|{}|}}", escaped.join(",")));
        number
    }
}

/// The plugin fixes as code actions: `PluginCodeActionsProducer.
/// getFixActions` (`_convertFixes`), each with its priority.
fn plugin_fixes(result: &Value, ask: &Ask, caps: &Caps, docs: &mut Docs<'_>) -> Vec<(Value, i64)> {
    let mut actions = Vec::new();
    for fixes in result["fixes"].as_array().into_iter().flatten() {
        // `(_) => lineInfo`: every location over the request's file.
        let lines = Arc::clone(&ask.lines);
        let diagnostic = diagnostic(&fixes["error"], caps, &mut |_: &Path| {
            Some(Arc::clone(&lines))
        });
        for fix in fixes["fixes"].as_array().into_iter().flatten() {
            let change = &fix["change"];
            let kind = action_kind(change["id"].as_str(), "quickfix");
            if !ask.includes(&kind, caps) {
                continue;
            }
            let action = literal(
                change,
                kind,
                "fix from plugin",
                ask,
                caps,
                docs,
                diagnostic.clone(),
            );
            actions.push((action, fix["priority"].as_i64().unwrap_or(0)));
        }
    }
    actions
}

/// The plugin assists: `getAssistActions` (`_convertAssist`).
fn plugin_assists(
    result: &Value,
    ask: &Ask,
    caps: &Caps,
    docs: &mut Docs<'_>,
) -> Vec<(Value, i64)> {
    let mut actions = Vec::new();
    for assist in result["assists"].as_array().into_iter().flatten() {
        let change = &assist["change"];
        let kind = action_kind(change["id"].as_str(), "refactor");
        if !ask.includes(&kind, caps) {
            continue;
        }
        let action = literal(change, kind, "assist from plugin", ask, caps, docs, None);
        actions.push((action, assist["priority"].as_i64().unwrap_or(0)));
    }
    actions
}

/// The server's response list with the plugin's fixes and assists
/// merged in as the server merges its plugin isolate's. `None` when the
/// server's list does not have the shape this proof reads (the caller
/// then sends it as it came).
pub(super) fn merge(
    server: &[Value],
    fixes: Option<&Value>,
    assists: Option<&Value>,
    ask: &Ask,
    caps: &Caps,
    docs: &mut Docs<'_>,
) -> Option<Vec<Value>> {
    // Both producers only answer with literals (`allowCodeActionLiterals`).
    if !caps.literals {
        return None;
    }
    let kind_of = |action: &Value| action["kind"].as_str().map(str::to_owned);
    let section = |kind: &str| {
        if kind == "quickfix" || kind.starts_with("quickfix.") {
            1
        } else if kind == "refactor" || kind.starts_with("refactor.") {
            2
        } else {
            0
        }
    };
    // `_computeActions`: source actions, then the sorted fixes, then the
    // sorted assists, then the refactors.
    let mut sources = Vec::new();
    let mut server_fixes = Vec::new();
    let mut server_assists = Vec::new();
    let mut refactors = Vec::new();
    for action in server {
        let kind = kind_of(action)?;
        match section(&kind) {
            0 if server_fixes.is_empty() && server_assists.is_empty() && refactors.is_empty() => {
                sources.push(action.clone());
            }
            1 if server_assists.is_empty() && refactors.is_empty() => {
                server_fixes.push(action.clone());
            }
            2 => match assist_priority(caps.line, &kind) {
                Some(priority) if refactors.is_empty() => {
                    server_assists.push((action.clone(), priority));
                }
                Some(_) => return None,
                None => refactors.push(action.clone()),
            },
            _ => return None,
        }
    }
    let plugin_fixes = fixes
        .filter(|_| ask.any_of("quickfix"))
        .map(|result| plugin_fixes(result, ask, caps, docs))
        .unwrap_or_default();
    let plugin_assists = assists
        .filter(|_| ask.any_of("refactor"))
        .map(|result| plugin_assists(result, ask, caps, docs))
        .unwrap_or_default();
    // Every server fix outranks every plugin fix (module docs): its
    // priority only has to sort above 1.
    let fixes: Vec<(Value, i64)> = server_fixes
        .into_iter()
        .map(|action| (action, i64::MAX))
        .chain(plugin_fixes)
        .collect();
    let assists: Vec<(Value, i64)> = server_assists.into_iter().chain(plugin_assists).collect();
    let start = ask.start;
    let mut merged = sources;
    merged.extend(sort(fixes, start));
    merged.extend(sort(assists, start));
    merged.extend(refactors);
    Some(merged)
}

/// `_CodeActionSorter.sort`: deduplicated by title (the action nearest
/// the range's start column kept, the diagnostics of others with the same
/// edit merged into it), then by priority descending, first occurrence
/// first.
fn sort(actions: Vec<(Value, i64)>, start: (u32, u32)) -> Vec<Value> {
    let mut groups: Vec<(String, Vec<(Value, i64)>)> = Vec::new();
    for (action, priority) in actions {
        let title = action["title"].as_str().unwrap_or_default().to_owned();
        match groups.iter_mut().find(|(seen, _)| *seen == title) {
            Some((_, group)) => group.push((action, priority)),
            None => groups.push((title, vec![(action, priority)])),
        }
    }
    let distance = |action: &Value| {
        let column = action["diagnostics"][0]["range"]["start"]["character"]
            .as_i64()
            .unwrap_or(i64::from(start.1));
        (column - i64::from(start.1)).abs()
    };
    let mut deduped: Vec<(Value, i64, usize)> = groups
        .into_iter()
        .enumerate()
        .map(|(index, (_, mut group))| {
            if group.len() == 1 {
                let (action, priority) = group.pop().expect("one");
                return (action, priority, index);
            }
            // A stable sort: the server's `List.sort` is an insertion sort
            // at these sizes.
            group.sort_by_key(|(action, _)| distance(action));
            let (first, priority) = group[0].clone();
            let mut diagnostics: Vec<Value> =
                first["diagnostics"].as_array().cloned().unwrap_or_default();
            for (other, _) in &group[1..] {
                let same = if first.get("edit").is_some() {
                    first["edit"] == other["edit"]
                } else {
                    first.get("command").is_some() && first["command"] == other["command"]
                };
                if same {
                    diagnostics
                        .extend(other["diagnostics"].as_array().cloned().unwrap_or_default());
                }
            }
            let mut action = json!({
                "title": first["title"],
                "kind": first["kind"],
                "diagnostics": diagnostics,
            });
            for key in ["edit", "command"] {
                if let Some(value) = first.get(key) {
                    action[key] = value.clone();
                }
            }
            (action, priority, index)
        })
        .collect();
    deduped.sort_by(|a, b| b.1.cmp(&a.1).then(a.2.cmp(&b.2)));
    deduped.into_iter().map(|(action, _, _)| action).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn lines_of(text: &str) -> Arc<LineInfo> {
        Arc::new(LineInfo::of(&utf16(text)))
    }

    fn vscode() -> Caps {
        vscode_on(Line::V3_12, false)
    }

    /// VS Code's capabilities against a server of `line`, with the
    /// standard snippet edit when `standard`.
    fn vscode_on(line: Line, standard: bool) -> Caps {
        let mut caps = json!({
            "textDocument": {
                "publishDiagnostics": {"tagSupport": {"valueSet": [1, 2]}, "codeDescriptionSupport": true},
                "codeAction": {"codeActionLiteralSupport": {"codeActionKind": {"valueSet":
                    ["", "quickfix", "refactor", "refactor.extract", "refactor.inline",
                     "refactor.rewrite", "source", "source.organizeImports"]}}}},
            "workspace": {"workspaceEdit": {"documentChanges": true,
                "resourceOperations": ["create", "rename", "delete"]}},
            "experimental": {"snippetTextEdit": true},
        });
        if standard {
            caps["workspace"]["workspaceEdit"]["snippetEditSupport"] = json!(true);
        }
        Caps::of(&caps, line)
    }

    fn error(code: &str, correction: Option<&str>) -> Value {
        let mut error = json!({"severity": "INFO", "type": "LINT",
            "location": {"file": "/w/lib/a.dart", "offset": 4, "length": 3,
                "startLine": 1, "startColumn": 5, "endLine": 1, "endColumn": 8},
            "message": "No bools", "code": code, "hasFix": true,
            "url": "https://example.com/rules/no_bools"});
        if let Some(correction) = correction {
            error["correction"] = json!(correction);
        }
        error
    }

    /// `pluginToDiagnostic`: the correction on a new line, the range from
    /// the 1-based fields, the code description only when supported, the
    /// tags of the server's table, related information over the lines.
    #[test]
    fn plugin_errors_become_the_servers_diagnostics() {
        let caps = vscode();
        let mut lines = |_: &Path| Some(lines_of("abc\ndefgh\n"));
        let diag = diagnostic(&error("no_bools", Some("Use an int.")), &caps, &mut lines)
            .expect("a diagnostic");
        assert_eq!(
            diag,
            json!({"range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 7}},
                "severity": 3, "code": "no_bools", "source": "dart",
                "message": "No bools\nUse an int.",
                "codeDescription": {"href": "https://example.com/rules/no_bools"}})
        );
        let mut bare = error("deprecated_member_use", None);
        bare["location"]["endLine"] = json!(-1);
        bare["severity"] = json!("WARNING");
        bare["contextMessages"] = json!([{"message": "here",
            "location": {"file": "/w/lib/b.dart", "offset": 5, "length": 2}}]);
        let mut caps = caps;
        caps.code_description = false;
        let diag = diagnostic(&bare, &caps, &mut lines).expect("a diagnostic");
        assert_eq!(
            diag["range"],
            json!({"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}})
        );
        assert_eq!(diag["severity"], 2);
        assert_eq!(diag["tags"], json!([2]));
        assert_eq!(diag["message"], "No bools");
        assert!(diag.get("codeDescription").is_none());
        assert_eq!(
            diag["relatedInformation"],
            json!([{"location": {"uri": "file:///w/lib/b.dart",
                "range": {"start": {"line": 1, "character": 1}, "end": {"line": 1, "character": 3}}},
                "message": "here"}])
        );
    }

    fn ask() -> Ask {
        Ask {
            path: "/w/lib/a.dart".into(),
            start: (0, 5),
            only: None,
            lines: lines_of("bool b = false;\n"),
            offset: 5,
            length: 0,
        }
    }

    fn change(message: &str, id: Option<&str>, edit: Value) -> Value {
        let mut change = json!({"message": message, "edits": [{"file": "/w/lib/a.dart",
            "fileStamp": 0, "edits": [edit]}], "linkedEditGroups": []});
        if let Some(id) = id {
            change["id"] = json!(id);
        }
        change
    }

    fn version(path: &Path) -> Value {
        json!({"uri": file_uri(path), "version": 3})
    }

    /// Plugin fixes go after every server fix, plugin assists among the
    /// server's by priority, sources and refactors stay where they are;
    /// kinds follow `toCodeActionKind`, literals log `fix from plugin`.
    #[test]
    fn code_actions_merge_as_the_server_sorts_them() {
        let caps = vscode();
        let ask = ask();
        let server = vec![
            json!({"title": "Organize Imports", "kind": "source.organizeImports", "command": {}}),
            json!({"title": "Wrap", "kind": "quickfix.wrap", "diagnostics": [], "edit": {}}),
            json!({"title": "Add 'late'", "kind": "refactor.add.late", "edit": {}}),
            json!({"title": "Use curly braces", "kind": "refactor.surround.curlyBraces", "edit": {}}),
            json!({"title": "Extract Method", "kind": "refactor.extract", "command": {}}),
        ];
        let edit = json!({"offset": 9, "length": 5, "replacement": "true"});
        let fixes = json!({"fixes": [{"error": error("no_bools", None), "fixes": [
            {"priority": 1, "change": change("Invert", Some("dart.fix.invert"), edit.clone())},
            {"priority": 1, "change": change("Ignore 'no_bools' for this line", Some("ignore.line"), edit.clone())}]}]});
        let assists = json!({"assists": [
            {"priority": 31, "change": change("High", Some("p.high"), edit.clone())},
            {"priority": 30, "change": change("Same", None, edit.clone())},
            {"priority": 1, "change": change("Low", Some("p.low"), edit.clone())}]});
        let mut lines = |_: &Path| None;
        let mut docs = Docs {
            version: &version,
            lines: &mut lines,
        };
        let merged = merge(
            &server,
            Some(&fixes),
            Some(&assists),
            &ask,
            &caps,
            &mut docs,
        )
        .expect("merged");
        let titles: Vec<&str> = merged
            .iter()
            .map(|a| a["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            titles,
            [
                "Organize Imports",
                "Wrap",
                "Invert",
                "Ignore 'no_bools' for this line",
                "High",
                "Add 'late'",
                "Use curly braces",
                "Same",
                "Low",
                "Extract Method"
            ]
        );
        let invert = &merged[2];
        assert_eq!(invert["kind"], "quickfix.invert");
        assert_eq!(merged[3]["kind"], "quickfix.ignore.line");
        assert_eq!(merged[7]["kind"], "refactor");
        assert_eq!(
            invert["command"]["arguments"][0]["action"],
            "fix from plugin"
        );
        assert_eq!(
            merged[4]["command"]["arguments"][0]["action"],
            "assist from plugin"
        );
        assert_eq!(invert["diagnostics"][0]["code"], "no_bools");
        assert_eq!(merged[4]["diagnostics"], json!([]));
        assert_eq!(
            invert["edit"],
            json!({"documentChanges": [{"textDocument": {"uri": "file:///w/lib/a.dart", "version": 3},
                "edits": [{"range": {"start": {"line": 0, "character": 9}, "end": {"line": 0, "character": 14}},
                    "newText": "true"}]}]})
        );
        // `only: [quickfix]` keeps the fixes alone; `refactor.extract`
        // filters every plugin assist out by kind.
        let mut only = ask;
        only.only = Some(vec!["quickfix".into()]);
        let server_fixes = &server[1..2];
        let merged = merge(
            server_fixes,
            Some(&fixes),
            Some(&assists),
            &only,
            &caps,
            &mut docs,
        )
        .expect("merged");
        assert_eq!(merged.len(), 3);
        only.only = Some(vec!["refactor.extract".into()]);
        let merged = merge(
            &server[4..],
            Some(&fixes),
            Some(&assists),
            &only,
            &caps,
            &mut docs,
        )
        .expect("merged");
        assert_eq!(merged.len(), 1);
        // No literal support: the server's list stands.
        let mut commands = vscode();
        commands.literals = false;
        assert!(
            merge(
                &server,
                Some(&fixes),
                None,
                &self::ask(),
                &commands,
                &mut docs
            )
            .is_none()
        );
        // An assist after a refactor is no shape the proof reads.
        let odd = vec![server[4].clone(), server[2].clone()];
        assert!(merge(&odd, None, None, &self::ask(), &vscode(), &mut docs).is_none());
    }

    /// Two actions with one title keep the one nearest the cursor and
    /// merge the diagnostics of the same edit; the group keeps its first
    /// place unless a plugin action (priority 1) wins it.
    #[test]
    fn duplicate_titles_dedupe_nearest_the_cursor() {
        let at = |column: u32| {
            json!({"title": "T", "kind": "quickfix", "edit": {"e": 1},
                "diagnostics": [{"range": {"start": {"line": 0, "character": column}}, "code": column}]})
        };
        let other = json!({"title": "U", "kind": "quickfix", "edit": {}});
        let sorted = sort(vec![(at(9), 50), (other.clone(), 40), (at(5), 1)], (0, 5));
        assert_eq!(sorted[0]["title"], "U");
        assert_eq!(sorted[1]["diagnostics"][0]["code"], 5);
        assert_eq!(sorted[1]["diagnostics"][1]["code"], 9);
        let sorted = sort(vec![(at(5), 50), (other, 40), (at(9), 1)], (0, 5));
        assert_eq!(sorted[0]["title"], "T");
        assert_eq!(sorted[0]["diagnostics"].as_array().map(Vec::len), Some(2));
    }

    /// A single-edit change with a selection or linked groups becomes a
    /// snippet edit when the client takes them; otherwise plain edits,
    /// reversed, with new files created first.
    #[test]
    fn workspace_edits_follow_the_clients_capabilities() {
        let caps = vscode();
        let ask = ask();
        let mut lines = |_: &Path| Some(lines_of("x\n"));
        let mut docs = Docs {
            version: &version,
            lines: &mut lines,
        };
        let mut snippet = change(
            "S",
            None,
            json!({"offset": 0, "length": 4, "replacement": "a$b}c"}),
        );
        snippet["selection"] = json!({"file": "/w/lib/a.dart", "offset": 1});
        snippet["selectionLength"] = json!(2);
        let edit = workspace_edit(&snippet, &ask, &caps, &mut docs);
        assert_eq!(
            edit["documentChanges"][0]["edits"][0]["newText"], "a${0:\\$b}}c",
            "plain text keeps its brace"
        );
        assert_eq!(
            edit["documentChanges"][0]["edits"][0]["insertTextFormat"],
            2
        );
        let mut grouped = change(
            "G",
            None,
            json!({"offset": 0, "length": 0, "replacement": "int x = x;"}),
        );
        grouped["linkedEditGroups"] = json!([{"length": 1, "suggestions": [],
            "positions": [{"file": "/w/lib/a.dart", "offset": 4}, {"file": "/w/lib/a.dart", "offset": 8}]}]);
        let edit = workspace_edit(&grouped, &ask, &caps, &mut docs);
        assert_eq!(
            edit["documentChanges"][0]["edits"][0]["newText"],
            "int ${0:x} = ${0:x};"
        );
        let mut choices = grouped.clone();
        choices["linkedEditGroups"][0]["suggestions"] =
            json!([{"value": "y", "kind": "VARIABLE"}, {"value": "x", "kind": "VARIABLE"}]);
        let edit = workspace_edit(&choices, &ask, &caps, &mut docs);
        assert_eq!(
            edit["documentChanges"][0]["edits"][0]["newText"],
            "int ${1|x,y|} = ${1|x,y|};"
        );
        let multi = json!({"message": "M", "edits": [
            {"file": "/w/lib/a.dart", "fileStamp": 0, "edits": [
                {"offset": 5, "length": 0, "replacement": "b"}, {"offset": 1, "length": 0, "replacement": "a"}]},
            {"file": "/w/lib/new.dart", "fileStamp": -1, "edits": [{"offset": 0, "length": 0, "replacement": "n"}]}]});
        let edit = workspace_edit(&multi, &ask, &caps, &mut docs);
        let changes = edit["documentChanges"].as_array().expect("changes");
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0]["edits"][0]["newText"], "a");
        assert_eq!(
            changes[1],
            json!({"kind": "create", "uri": "file:///w/lib/new.dart"})
        );
        let mut plain = vscode();
        plain.document_changes = false;
        let edit = workspace_edit(&snippet, &ask, &plain, &mut docs);
        assert_eq!(
            edit["changes"]["file:///w/lib/a.dart"][0]["newText"],
            "a$b}c"
        );
    }

    /// 3.13's `createWorkspaceEdit`: the standard snippet edit when the
    /// client takes it (`{range, snippet: {kind, value}}`), the
    /// experimental one otherwise; 3.12 knows only the experimental one,
    /// whatever the client says.
    #[test]
    fn snippet_edits_follow_the_servers_line() {
        let ask = ask();
        let mut lines = |_: &Path| Some(lines_of("x\n"));
        let mut docs = Docs {
            version: &version,
            lines: &mut lines,
        };
        let mut snippet = change(
            "S",
            None,
            json!({"offset": 0, "length": 4, "replacement": "a$b}c"}),
        );
        snippet["selection"] = json!({"file": "/w/lib/a.dart", "offset": 1});
        snippet["selectionLength"] = json!(2);
        let standard = workspace_edit(&snippet, &ask, &vscode_on(Line::V3_13, true), &mut docs);
        let edit = &standard["documentChanges"][0]["edits"][0];
        assert_eq!(
            edit["snippet"],
            json!({"kind": "snippet", "value": "a${0:\\$b}}c"})
        );
        assert!(edit.get("newText").is_none() && edit.get("insertTextFormat").is_none());
        assert_eq!(
            edit["range"],
            json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}})
        );
        for caps in [vscode_on(Line::V3_13, false), vscode_on(Line::V3_12, true)] {
            let legacy = workspace_edit(&snippet, &ask, &caps, &mut docs);
            let edit = &legacy["documentChanges"][0]["edits"][0];
            assert_eq!(edit["insertTextFormat"], 2);
            assert_eq!(edit["newText"], "a${0:\\$b}}c");
            assert!(edit.get("snippet").is_none());
        }
        let mut only_standard = vscode_on(Line::V3_13, true);
        only_standard.legacy_snippets = false;
        let edit = workspace_edit(&snippet, &ask, &only_standard, &mut docs);
        assert!(
            edit["documentChanges"][0]["edits"][0]
                .get("snippet")
                .is_some()
        );
    }

    /// Each line's own `DartAssistKind` table: 3.13 adds and renames kinds.
    #[test]
    fn assist_priorities_are_the_lines_own() {
        assert_eq!(assist_priority(Line::V3_12, "refactor.add.typeName"), None);
        assert_eq!(
            assist_priority(Line::V3_13, "refactor.add.typeName"),
            Some(30)
        );
        assert_eq!(
            assist_priority(Line::V3_12, "refactor.convert.toSecondaryConstructor"),
            Some(30)
        );
        assert_eq!(
            assist_priority(Line::V3_13, "refactor.convert.toSecondaryConstructor"),
            None
        );
        assert_eq!(
            assist_priority(Line::V3_13, "refactor.surround.block"),
            Some(38)
        );
        assert_eq!(Line::of((3, 12)), Line::V3_12);
        assert_eq!(Line::of((3, 13)), Line::V3_13);
    }
}
