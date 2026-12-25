//! The CLI's output-format layer: the one `--format <lon|json|text>` axis
//! every verb with output carries, and the three emitters.
//!
//! * `lon` (the default) — canonical LON ([Language Object Notation v1],
//!   the `lon` crate) over the value: record tables factor repeated keys,
//!   safe strings drop their quotes — the compact AI-first data face. The
//!   default is a constant, never the terminal's shape: the same
//!   invocation prints the same bytes piped or on a TTY.
//! * `json` — the frozen single-line JSON shapes (the oracle-parity
//!   envelope on the diagnostic faces, the frozen v1 contracts elsewhere),
//!   unchanged for jq consumers.
//! * `text` — the human face: bespoke renderings on the read verbs that
//!   warrant one (analyze groups, the fix listing, the packages table,
//!   session identity lines), the indented value everywhere else; write
//!   faces fall back to `lon` (their output is a record, not prose).
//!
//! The three faces encode the same value — there is no key-renaming
//! layer. The producers own the vocabulary: the command faces emit the
//! short `snake_case` table the daemon's `dartq/*` answers share natively
//! (`v`, `diags`, `sev`, `decls`, `refs`, `off`, and so on), and the two
//! frozen long-spelling contracts keep theirs on every face — the
//! diagnostic faces' json envelope (the oracle-parity dialect) and the
//! compat report's `schema_version`. The analyze lon document itself is
//! the shared builder in `dartq_commands::analyze::diags_document`
//! (#2657: one encoder, both the CLI and the daemon/MCP faces render
//! through) — re-exported here as the CLI face's spelling.
//!
//! [Language Object Notation v1]: https://github.com/fluttercandies/lon/blob/main/spec/lon-v1.md

#![allow(clippy::semicolon_if_nothing_returned)]
use clap::ValueEnum;

// The relocated per-format renderers (#2627/#2629): the one writer per
// format — `dartq-commands::render` — that the cold path here and the
// daemon's routed faces both call; re-exported so the CLI's call sites
// keep their spelling. The analyze/check `lon` face prints through
// `write_diags_lon` (the streaming row emitter — byte-identical to the
// shared `diags_document` builder's codec line without materializing the
// value graph that trips the codec's element budget at whole-repo scale).
pub(crate) use dartq_commands::render::{
    lon_line, write_diags_lon, write_human, write_json_value, write_lon, write_text_value,
};

/// The unified `--format` axis. `lon` is the constant default; an invalid
/// spelling is clap's usage error (exit 64), the same tier every other
/// flag typo takes.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
    /// Canonical LON (the default).
    Lon,
    /// Single-line JSON, the frozen shapes (jq consumers).
    Json,
    /// Human rendering on the read faces; write faces fall back to lon.
    Text,
}

/// A face's stdout: what the face writes is held in memory and goes out
/// in one `write_all` — one hold of the stdout lock — at each flush and
/// at the drop, so every document reaches the reader whole, however long
/// (a `BufWriter<Stdout>` writes a document past its 8 KiB buffer in
/// pieces another thread's write may land between), and no lock is held
/// while the face computes. A face unwinding from a panic prints nothing
/// of its document: a partial set never poses as a result. Streams (the
/// daemon's and MCP's frames) flush at each frame.
#[derive(Default)]
pub(crate) struct Document(Vec<u8>);

impl std::io::Write for Document {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.0.is_empty() {
            let mut stdout = std::io::stdout();
            stdout.write_all(&self.0)?;
            self.0.clear();
            stdout.flush()?;
        }
        Ok(())
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = std::io::Write::flush(self);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    /// A document far past a `BufWriter`'s 8 KiB, written in small pieces
    /// while another thread writes stdout as fast as it can, reaches
    /// stdout whole: the other thread's lines land before or after it,
    /// never inside. The writes run in a self-spawned child, whose stdout
    /// the test reads.
    #[test]
    fn a_document_reaches_stdout_whole() {
        use std::io::Write as _;
        let piece = [b'~'; 1024];
        let document: Vec<u8> = std::iter::repeat_n(piece, 256).flatten().collect();
        if std::env::var_os("DARTQ_DOCUMENT_SELFTEST").is_some() {
            let done = std::sync::atomic::AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = std::io::stdout().write_all(b"x\n");
                    }
                });
                let mut out = super::Document::default();
                for _ in 0..256 {
                    out.write_all(&piece).expect("held");
                    std::thread::yield_now();
                }
                drop(out);
                done.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "output::tests::a_document_reaches_stdout_whole",
                "--nocapture",
            ])
            .env("DARTQ_DOCUMENT_SELFTEST", "1")
            .output()
            .expect("the child");
        assert!(child.status.success(), "the child passed");
        let printed = child.stdout;
        assert!(
            printed
                .windows(document.len())
                .any(|window| window == document.as_slice()),
            "the document is contiguous in the child's stdout"
        );
        assert_eq!(
            printed.iter().filter(|&&byte| byte == b'~').count(),
            document.len(),
            "and printed once"
        );
    }

    use serde_json::Value;

    use dartq_diagnostics::{
        AnalysisOutput, Diagnostic, FileId, Severity, SourceRange, UNDEFINED_IDENTIFIER,
    };

    use super::*;
    use dartq_commands::analyze::diags_document;

    /// A layout over the interned paths, optionally carrying an analysis
    /// root — the provider face the lon byte pins project through.
    struct Layout {
        table: dartq_source::FileTable,
        root: Option<PathBuf>,
    }

    impl dartq_diagnostics::FileLayoutProvider for Layout {
        fn file_path(&self, file: FileId) -> &Path {
            self.table.path(file).expect("interned FileId")
        }

        fn analysis_root(&self) -> Option<&Path> {
            self.root.as_deref()
        }

        fn line_col(&self, _file: FileId, _offset: u32) -> (u32, u32) {
            (1, 27)
        }
    }

    fn published_diag(table: &mut dartq_source::FileTable, path: &Path) -> Diagnostic {
        let file = table.intern(path);
        Diagnostic::new(
            Severity::Error,
            UNDEFINED_IDENTIFIER,
            "Expected an identifier.",
            file,
            SourceRange {
                offset: 26,
                length: 1,
            },
            None,
        )
    }

    /// The emitters are one source: `lon` one canonical line (bare safe
    /// strings, record tables where they pay), `json` the frozen
    /// single-line shape, `text` the indented value — the same keys on
    /// every face, no renaming between them.
    #[test]
    fn emitters_shape_their_faces() {
        let value = serde_json::json!({"v": 1, "diags": []});
        let mut lon = Vec::new();
        write_lon(&mut lon, &value).expect("lon");
        assert_eq!(String::from_utf8(lon).expect("utf-8"), "{v:1 diags:[]}\n");

        let mut json = Vec::new();
        write_json_value(&mut json, &value).expect("json");
        assert_eq!(
            String::from_utf8(json).expect("utf-8"),
            "{\"v\":1,\"diags\":[]}\n",
            "the json face writes the value verbatim"
        );

        let mut text = Vec::new();
        write_text_value(&mut text, &value).expect("text");
        let text = String::from_utf8(text).expect("utf-8");
        assert!(text.contains("\"v\": 1"), "indented, same keys: {text}");
    }

    /// LON round-trips through the crate's own decoder: the emitted line
    /// decodes to the value (the canonical-encoding contract the e2e
    /// assertions lean on).
    #[test]
    fn lon_line_decodes_to_the_value() {
        let value = serde_json::json!({
            "v": 1,
            "sym": "users",
            "decls": [
                {"id": 1, "note": "01"},
                {"id": 2, "note": "02"},
            ],
        });
        let line = lon_line(&value);
        let decoded = lon::from_str::<Value>(&line).expect("decodes");
        assert_eq!(decoded, value);
        assert!(
            line.contains("[id note;1 \"01\";2 \"02\"]"),
            "the record table factors repeated keys; numeric-looking strings stay quoted: {line}"
        );
    }

    /// The shared builder's lon bytes — the face this crate prints and the
    /// daemon's `dartq/analyze` answers byte-for-byte (#2657): the empty
    /// set is the bare `{v:1 diags:[]}`, one row renders the object form,
    /// two uniform rows factor into the record table, and the root rides
    /// exactly once when rows exist.
    #[test]
    fn diags_document_lon_bytes_over_the_shared_builder() {
        let mut files = Layout {
            table: dartq_source::FileTable::new(),
            root: Some(PathBuf::from("/w/pkg")),
        };
        let empty: [Diagnostic; 0] = [];
        let output = AnalysisOutput {
            diagnostics: &empty,
            files: &files,
        };
        assert_eq!(
            lon_line(&diags_document(&output)),
            "{v:1 diags:[]}",
            "the empty set carries no root"
        );

        let one = [published_diag(
            &mut files.table,
            Path::new("/w/pkg/lib/a.dart"),
        )];
        let output = AnalysisOutput {
            diagnostics: &one,
            files: &files,
        };
        assert_eq!(
            lon_line(&diags_document(&output)),
            "{v:1 root:/w/pkg diags:[{code:undefined_identifier sev:error file:lib/a.dart \
             line:1 col:27 len:1 msg:\"Expected an identifier.\"}]}",
            "one row: the object form, no table header spent"
        );

        let two = [
            published_diag(&mut files.table, Path::new("/w/pkg/lib/a.dart")),
            published_diag(&mut files.table, Path::new("/w/pkg/lib/a.dart")),
        ];
        let output = AnalysisOutput {
            diagnostics: &two,
            files: &files,
        };
        assert_eq!(
            lon_line(&diags_document(&output)),
            "{v:1 root:/w/pkg diags:[code sev file line col len msg;undefined_identifier \
             error lib/a.dart 1 27 1 \"Expected an identifier.\";undefined_identifier error \
             lib/a.dart 1 27 1 \"Expected an identifier.\"]}",
            "two uniform rows factor into the record table"
        );
    }
}
