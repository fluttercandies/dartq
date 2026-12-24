//! Canonical source text: content-hashed at construction, borrowable as
//! `&str` with no per-access cost.
//!
//! A [`SourceText`] is the engine's unit of source: the canonical form is
//! one leading UTF-8 BOM stripped; a file that is not UTF-8 (a UTF-16 one
//! among them) reads as empty and is recorded as undecodable
//! ([`is_undecodable`]) — the analyzer's read layer fails on it, so
//! `dart analyze` reports nothing in it and a URI naming it does not
//! exist. The bytes are
//! held either owned (`Arc<str>`) or as a read-only file mapping
//! (`Arc<MappedRange>`); both variants are cheap-clone leases, so the
//! pending overlay, the apply batch, and the content store share one
//! allocation by refcount instead of copying text between seams.
//!
//! The [`ContentId`] is computed once at construction — every later
//! consumer (store insert, apply's content gate, snapshot entry keys)
//! reads the carried id instead of re-hashing. UTF-8 validation likewise
//! happens exactly once, at construction (SIMD-accelerated via
//! `simdutf8`); accessors assume it.
//!
//! # Mapping lifetime contract
//!
//! A mapped [`SourceText`] aliases the file's pages for as long as any
//! lease (or store slot) holds it. The file must not be truncated in place
//! while mapped — that would fault (`SIGBUS`) on later access, the same
//! posture as every read-only mmap consumer of live files (the upstream
//! rust-analyzer VFS loader, SQLite's read-only mmap mode). Workspace
//! mutations reach the engine through the overlay API, which replaces the
//! text wholesale and retires the mapping by refcount; disk edits are
//! picked up by re-load. In-place truncation of an analyzed file mid-
//! session is outside the contract, as it already is for every mmap-based
//! tool serving source from the page cache.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::fmt;
use std::fs::File;
use std::io::Read as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use memmap2::Mmap;

use crate::content_id::{ContentId, content_hash};

/// The largest source the engine accepts, in bytes.
///
/// Positions in the engine's universe are 32-bit ([`crate::SourceRange`],
/// [`crate::LineIndex`] line starts, UTF-16 offsets), and the binding
/// constraint is not the raw offsets — those stay `<= len` — but the
/// derived counts: a text of `len` bytes holds at most `len + 1` lines
/// (every byte a lone terminator), so line starts and 1-based line
/// numbers stay inside [`u32`] exactly while `len + 1 <= u32::MAX`. The
/// capacity is therefore one byte under the raw 4 GiB word, and a file of
/// exactly [`u32::MAX`] bytes is rejected too. The intake gates
/// (`MappedRange::open` at load, the engine's apply funnel at
/// residency) enforce this before any position is derived, so a resident
/// text never breaches it.
pub const MAX_SOURCE_BYTES: usize = u32::MAX as usize - 1;

/// The smallest file [`open_source`] maps; smaller files read into an
/// exact-size owned buffer. A mapping rounds every file up to whole pages
/// (16 KiB on Apple silicon) and spends one VM region per file, so at the
/// typical few-KiB source size it costs several times the text in resident
/// memory plus a map/unmap syscall pair; past this size the rounding is a
/// small fraction and the evictable page-cache backing wins.
pub const MMAP_MIN_BYTES: u64 = 128 * 1024;

/// Why [`open_mapped`] refused a file.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// The open/metadata/map I/O error, surfaced as-is.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The file exceeds [`MAX_SOURCE_BYTES`] — the engine's 32-bit span
    /// capacity. `len` is the file's byte size.
    #[error("source is {len} bytes, over the {MAX_SOURCE_BYTES}-byte analysis capacity")]
    TooLarge {
        /// The file's byte size.
        len: u64,
    },
    /// The file is not UTF-8 (a UTF-16 one among them): the analyzer
    /// cannot read it, so it is no source ([`open_source`] only).
    #[error("source is not UTF-8")]
    Undecodable,
}

/// Canonical source text with its content id baked in. `Clone` is a
/// refcount bump on both variants, never a text copy.
#[derive(Clone)]
pub struct SourceText {
    id: ContentId,
    inner: TextInner,
}

#[derive(Clone, Debug)]
pub(crate) enum TextInner {
    /// Owned canonical text (the overlay face, and the fallback for BOM'd
    /// or invalid-UTF-8 files).
    Owned(Arc<str>),
    /// A read-only mapping of the file; the text is `map[start..end]`
    /// (the BOM-stripped range).
    Mapped(Arc<MappedRange>),
}

/// A read-only file mapping carrying validated UTF-8 in `map[start..end]`.
#[derive(Debug)]
pub(crate) struct MappedRange {
    map: Mmap,
    range: Range<usize>,
}

impl SourceText {
    /// Wraps already-canonical `text` (the overlay face's contract: no
    /// second decode, a leading BOM stays content). Hashes once.
    #[must_use]
    pub fn owned(text: String) -> Self {
        let id = content_hash(text.as_bytes());
        Self {
            id,
            inner: TextInner::Owned(Arc::from(text)),
        }
    }

    /// Canonicalizes raw file bytes into engine text: exactly one leading
    /// UTF-8 BOM stripped; bytes that are not UTF-8 read as the empty
    /// text, the analyzer's content for a file it cannot read. The common
    /// case — valid UTF-8, no BOM — borrows `bytes` directly into the
    /// owned slot with a single copy (the bytes arrive borrowed, so
    /// something must own the text).
    #[must_use]
    pub fn canonical(bytes: &[u8]) -> Self {
        Self::decode(bytes).unwrap_or_else(|| Self::owned(String::new()))
    }

    /// [`SourceText::canonical`]'s text, `None` for bytes that are not
    /// UTF-8.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let stripped = strip_one_bom(bytes);
        let text = simdutf8::basic::from_utf8(stripped).ok()?;
        Some(Self {
            id: content_hash(stripped),
            inner: TextInner::Owned(Arc::from(text)),
        })
    }

    /// The content id — computed once at construction.
    #[must_use]
    pub const fn content_id(&self) -> ContentId {
        self.id
    }

    /// The canonical text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match &self.inner {
            TextInner::Owned(text) => text,
            TextInner::Mapped(mapped) => mapped.as_str(),
        }
    }

    /// The canonical text's bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.as_str().as_bytes()
    }

    /// Byte length of the canonical text.
    #[must_use]
    pub fn len(&self) -> usize {
        self.as_bytes().len()
    }

    /// Whether the canonical text is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether the text rides a file mapping (exposed for the store's
    /// zero-copy slot sharing and the memory tests).
    #[must_use]
    pub fn is_mapped(&self) -> bool {
        matches!(self.inner, TextInner::Mapped(_))
    }

    pub(crate) fn inner(&self) -> &TextInner {
        &self.inner
    }
}

impl fmt::Debug for SourceText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceText")
            .field("id", &self.id)
            .field("inner", &self.inner)
            .field("len", &self.len())
            .field("mapped", &self.is_mapped())
            .finish()
    }
}

impl MappedRange {
    /// Maps `path` read-only and builds the canonical [`SourceText`] from
    /// its bytes: BOM stripped into the mapped range, UTF-8 validated once
    /// here. Files whose bytes are not valid UTF-8 fall back to the owned
    /// canonical form (rare); an empty file cannot be mapped and takes the
    /// owned path directly.
    ///
    /// Files over [`MAX_SOURCE_BYTES`] are rejected on the metadata stat,
    /// before any mapping or read: the span gate keeps every engine
    /// offset u32, and refusing here skips the mapping and its validation
    /// pass for a file that can never enter residency. A file grown past
    /// this stat between the check and the mapping lands on the engine's
    /// apply-time gate — the intake funnel's backstop.
    pub(crate) fn open(path: &Path) -> Result<SourceText, OpenError> {
        Ok(Self::open_decoded(path)?.unwrap_or_else(|| SourceText::owned(String::new())))
    }

    /// [`MappedRange::open`]'s text, `None` for a file that is not UTF-8
    /// (recorded, [`is_undecodable`]).
    fn open_decoded(path: &Path) -> Result<Option<SourceText>, OpenError> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len > MAX_SOURCE_BYTES as u64 {
            return Err(OpenError::TooLarge { len });
        }
        if len == 0 {
            // mmap rejects zero-length mappings; empty text needs none.
            record_decoding(path, true);
            return Ok(Some(SourceText::owned(String::new())));
        }
        // Safety: a read-only mapping of a file we hold open; the mapping
        // lifetime contract on `SourceText` rules out in-place truncation
        // while any lease is alive.
        let map = unsafe { Mmap::map(&file)? };
        let stripped = strip_one_bom(&map);
        let decoded = simdutf8::basic::from_utf8(stripped);
        record_decoding(path, decoded.is_ok());
        let Ok(text) = decoded else {
            return Ok(None);
        };
        let start = text.as_ptr() as usize - map.as_ptr() as usize;
        let range = start..start + text.len();
        let id = content_hash(text.as_bytes());
        Ok(Some(SourceText {
            id,
            inner: TextInner::Mapped(Arc::new(MappedRange { map, range })),
        }))
    }

    pub(crate) fn as_str(&self) -> &str {
        let bytes = &self.map[self.range.clone()];
        debug_assert!(std::str::from_utf8(bytes).is_ok(), "validated at open");
        // Safety: `open` validated exactly this byte range as UTF-8, and
        // the range is immutable for the mapping's lifetime.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }
}

/// Strips exactly one leading UTF-8 BOM (oracle read-layer parity: all
/// spans are relative to the stripped text). A second BOM is content.
pub(crate) fn strip_one_bom(bytes: &[u8]) -> &[u8] {
    bytes
        .strip_prefix([0xEF, 0xBB, 0xBF].as_slice())
        .unwrap_or(bytes)
}

/// Loads the canonical text of the file at `path` as a mapping lease: one
/// leading BOM stripped into the mapped range, UTF-8 validated once here
/// (SIMD via `simdutf8`), content-hashed once. Files whose bytes are not
/// valid UTF-8 fall back to the owned canonical form (rare); an empty file
/// cannot be mapped and takes the owned path directly. Registering the
/// text with a store is a separate [`crate::SourceStore::put_text`] call — the
/// split is what lets the workspace walk take mappings in parallel and
/// insert them serially in load order.
///
/// The returned lease aliases the file's pages; see the mapping lifetime
/// contract on [`SourceText`].
///
/// # Errors
///
/// The open/metadata/map I/O errors, surfaced as-is, and the
/// [`OpenError::TooLarge`] rejection when the file exceeds
/// [`MAX_SOURCE_BYTES`] (the caller reports the rejection at the file's
/// own position and moves on — the rest of the load batch is unaffected).
pub fn open_mapped(path: &Path) -> Result<SourceText, OpenError> {
    MappedRange::open(path)
}

/// Loads the canonical text of the file at `path` in the cheapest resident
/// form: files of at least [`MMAP_MIN_BYTES`] as a mapping lease (exactly
/// [`open_mapped`]), smaller ones read into an exact-size owned buffer —
/// the same canonical text and [`ContentId`] either way (BOM strip, lossy
/// decode), so the choice is invisible to every consumer. The workspace
/// walk's loader: at 10⁵ few-KiB files, per-file mappings were the
/// dominant resident cost of the whole analysis.
///
/// # Errors
///
/// The open/metadata/read/map I/O errors, surfaced as-is, and the
/// [`OpenError::TooLarge`] rejection when the file exceeds
/// [`MAX_SOURCE_BYTES`].
pub fn open_source(path: &Path) -> Result<SourceText, OpenError> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len >= MMAP_MIN_BYTES {
        return MappedRange::open_decoded(path)?.ok_or(OpenError::Undecodable);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(OpenError::TooLarge {
            len: bytes.len() as u64,
        });
    }
    let text = SourceText::decode(&bytes);
    record_decoding(path, text.is_some());
    text.ok_or(OpenError::Undecodable)
}

/// Whether any file is recorded undecodable: a run with none (the usual
/// one) answers [`is_undecodable`] without the lock.
static ANY_UNDECODABLE: AtomicBool = AtomicBool::new(false);
/// The files the last load found not UTF-8, by [`crate::normalize_path`].
static UNDECODABLE: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Records whether the load of `path` decoded.
fn record_decoding(path: &Path, decoded: bool) {
    if decoded && !ANY_UNDECODABLE.load(Ordering::Acquire) {
        return;
    }
    let path = crate::normalize_path(path);
    let Ok(mut undecodable) = UNDECODABLE.lock() else {
        return;
    };
    match undecodable.iter().position(|known| *known == path) {
        Some(at) if decoded => {
            undecodable.swap_remove(at);
        }
        None if !decoded => undecodable.push(path),
        _ => {}
    }
    ANY_UNDECODABLE.store(!undecodable.is_empty(), Ordering::Release);
}

/// Whether the last load of the file at the normalized `path`
/// ([`crate::normalize_path`]) in this process found bytes that are not
/// UTF-8: the analyzer cannot read such a file, so a URI naming it does
/// not exist.
#[must_use]
pub fn is_undecodable(path: &Path) -> bool {
    ANY_UNDECODABLE.load(Ordering::Acquire)
        && UNDECODABLE
            .lock()
            .is_ok_and(|undecodable| undecodable.iter().any(|known| known == path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_strips_exactly_one_bom() {
        let text = SourceText::canonical("\u{FEFF}var x;".as_bytes());
        assert_eq!(text.as_str(), "var x;");

        // A second BOM is content, not a second strip.
        let double = SourceText::canonical("\u{FEFF}\u{FEFF}x".as_bytes());
        assert_eq!(double.as_str(), "\u{FEFF}x");

        let bare = SourceText::canonical(b"var x;");
        assert_eq!(bare.as_str(), "var x;");

        // A BOM-only file strips to empty.
        let only = SourceText::canonical("\u{FEFF}".as_bytes());
        assert_eq!(only.as_str(), "");
    }

    #[test]
    fn canonical_reads_invalid_utf8_as_empty() {
        // The analyzer cannot read such a file: its content is empty.
        let text = SourceText::canonical(b"a\xffb");
        assert_eq!(text.as_str(), "");
        assert!(!text.is_mapped());
    }

    /// A UTF-16 file (or any not UTF-8) is no source, small or mapped,
    /// and is recorded undecodable until a load decodes it again; the
    /// store's own load reads it empty.
    #[test]
    fn a_file_that_is_not_utf8_is_recorded() {
        let dir = std::env::temp_dir().join(format!("dq_text_utf16_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let small = dir.join("small.dart");
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("int x = 1;\n".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&small, &utf16).expect("write");
        let large = dir.join("large.dart");
        let mut big = utf16.clone();
        big.resize(usize::try_from(MMAP_MIN_BYTES).expect("size") + 2, 0);
        std::fs::write(&large, &big).expect("write");
        for path in [&small, &large] {
            assert!(matches!(open_source(path), Err(OpenError::Undecodable)));
            assert!(is_undecodable(&crate::normalize_path(path)));
            assert_eq!(MappedRange::open(path).expect("open").as_str(), "");
        }
        std::fs::write(&small, "int x = 1;\n").expect("write");
        assert_eq!(open_source(&small).expect("open").as_str(), "int x = 1;\n");
        assert!(!is_undecodable(&crate::normalize_path(&small)));
        assert!(is_undecodable(&crate::normalize_path(&large)));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn owned_keeps_a_leading_bom_as_content() {
        // The overlay face hands over pre-canonicalized text: no second
        // strip, no second decode.
        let text = SourceText::owned("\u{FEFF}var x;".to_string());
        assert_eq!(text.as_str(), "\u{FEFF}var x;");
    }

    #[test]
    fn content_id_matches_the_house_hash_of_the_text() {
        let text = SourceText::canonical(b"void main() {}");
        assert_eq!(text.content_id(), content_hash(b"void main() {}"));
        // A BOM'd file canonicalizes to the stripped text, so its identity
        // is the stripped bytes' hash — the same id as the BOM-free file.
        let bomd = SourceText::canonical("\u{FEFF}void main() {}".as_bytes());
        assert_eq!(
            bomd.content_id(),
            text.content_id(),
            "a BOM'd file's identity is its stripped text's"
        );
    }

    #[test]
    fn clone_shares_allocation_not_bytes() {
        let text = SourceText::owned("shared".to_string());
        let lease = text.clone();
        assert_eq!(lease.as_str(), "shared");
        assert!(matches!(lease.inner, TextInner::Owned(_)));
        assert_eq!(lease.len(), 6);
        assert!(!lease.is_empty());
    }

    /// The span-capacity gate (#1543): a file over [`MAX_SOURCE_BYTES`] is
    /// rejected on the metadata stat, before any mapping. The fixture is a
    /// sparse file — `set_len` sizes it without writing blocks, so the test
    /// costs no disk and no read pass; what the gate checks is exactly the
    /// metadata length the fixture sets.
    #[test]
    fn open_rejects_files_over_the_span_capacity() {
        let path =
            std::env::temp_dir().join(format!("dartq-source-cap-{}.dart", std::process::id()));
        let file = File::create(&path).expect("create sparse fixture");
        file.set_len(MAX_SOURCE_BYTES as u64 + 1)
            .expect("size fixture");
        drop(file);

        match open_mapped(&path) {
            Err(OpenError::TooLarge { len }) => {
                assert_eq!(len, MAX_SOURCE_BYTES as u64 + 1);
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
        std::fs::remove_file(&path).expect("remove fixture");
    }

    /// The capacity value is the u32 line-count bound, not the raw word: a
    /// text of `len` bytes holds at most `len + 1` lines (every byte a lone
    /// terminator), so line starts and 1-based line numbers stay inside u32
    /// exactly while `len <= u32::MAX - 1`. Pins the one-byte headroom that
    /// keeps the whole `LineIndex` count family invariant-true behind the
    /// intake gates.
    #[test]
    fn capacity_is_the_u32_line_count_bound() {
        assert_eq!(MAX_SOURCE_BYTES, u32::MAX as usize - 1);
    }

    /// The rejection's display names both sizes: the file's and the capacity's
    /// — the notice faces render it verbatim for the user.
    #[test]
    fn too_large_error_names_both_sizes() {
        let line = OpenError::TooLarge {
            len: MAX_SOURCE_BYTES as u64 + 1,
        }
        .to_string();
        assert!(
            line.contains(&MAX_SOURCE_BYTES.to_string()),
            "names the capacity: {line}"
        );
        assert!(
            line.contains(&(MAX_SOURCE_BYTES as u64 + 1).to_string()),
            "names the file size: {line}"
        );
    }

    /// `open_source` yields the canonical text and id of `open_mapped` on
    /// both sides of the mapping threshold, BOM included; only the resident
    /// form differs. A file that is not UTF-8 maps empty and is no source.
    #[test]
    fn open_source_matches_open_mapped() {
        let dir = std::env::temp_dir().join(format!("dartq-source-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let large = "x".repeat(usize::try_from(MMAP_MIN_BYTES).expect("fits") + 7);
        let invalid = dir.join("invalid.dart");
        std::fs::write(&invalid, b"a\xffb").expect("write");
        assert_eq!(open_mapped(&invalid).expect("mapped").as_str(), "");
        assert!(matches!(open_source(&invalid), Err(OpenError::Undecodable)));
        let cases: [(&str, Vec<u8>); 3] = [
            ("small", b"var x = 1;\n".to_vec()),
            ("bom", "\u{FEFF}var y;".as_bytes().to_vec()),
            ("large", large.into_bytes()),
        ];
        for (name, bytes) in cases {
            let path = dir.join(format!("{name}.dart"));
            std::fs::write(&path, &bytes).expect("write");
            let mapped = open_mapped(&path).expect("mapped");
            let source = open_source(&path).expect("source");
            assert_eq!(source.as_str(), mapped.as_str(), "{name}");
            assert_eq!(source.content_id(), mapped.content_id(), "{name}");
            assert_eq!(source.is_mapped(), name == "large", "{name} resident form");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
