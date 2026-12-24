//! The dartq engine facade: one analysis context, two-phase content
//! updates, and topologically ordered library recompute.
//!
//! # Shape
//!
//! * One [`Engine`] binds the immutable context — content store, SDK
//!   snapshot, package identity table, and the pub config the URI layer
//!   resolves against. Context change = new Engine.
//! * [`Engine::set_content`] / [`Engine::remove_file`] only enqueue into the
//!   pending overlay (official `changeFile`: enqueue, never compute);
//!   [`Engine::apply_pending`] is the barrier that runs the `ContentId` gate,
//!   the per-file facts recompute, and the L1 cascade.
//! * [`Engine::analyze`] applies as its fixed first phase, recomputes dirty
//!   libraries in import-edge topological order on the batch fan-out, and
//!   returns the merged, canonically sorted diagnostic set.
//! * [`EngineEvent`]s arrive on a synchronous `FnMut` callback, in work
//!   order; the returned diagnostics are in canonical order — the two are
//!   deliberately distinct.
//!
//! # Module layout
//!
//! `state` (residency + overlay + reverse edges), `l1` (apply), `pipeline`
//! (analyze), `cycle`, `budget`
//! (the memory-budget runtime), `store` (the
//! L3 content-addressed store), `event`, `cancel`, `query` (the `query
//! symbol` face), `semdiag` (the default semantic diagnoser, #236),
//! `reachability` (the per-declaration entry-reachability pass, #1199),
//! `analysis_options`, `context` +
//! `scheduler` (the multi-context runtime substrate — contexts, overlays,
//! scheduling, cancellation —).
//!
//! # The semantic diagnostics seam (#120/#121)
//!
//! The engine assembles syntax (scan + parse recovery) and URI-layer
//! diagnostics itself. Semantic diagnosis — `undefined_*`, `wrong_number_*`,
//! the part/part-of family — plugs in through [`SemanticDiagnoser`]: the
//! trait lives here so the engine needs no dependency edge back upward, and
//! the engine ships the default implementor ([`semdiag::Diagnoser`], #236),
//! which folds `dartq_semantic::diagnose_with` over the [`LibraryView`] faces.
//! With no diagnoser configured the engine under-reports exactly those
//! families and nothing else.

#![allow(
    clippy::cast_possible_truncation,
    clippy::semicolon_if_nothing_returned
)]
#![allow(clippy::assert_is_empty)]
#![allow(clippy::used_underscore_binding)]
#![allow(clippy::type_complexity)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::items_after_statements)]
#![allow(clippy::match_same_arms)]
#![allow(clippy::similar_names)]
#![allow(clippy::format_collect)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::needless_pass_by_value)]
#![allow(clippy::unused_self)]
#![allow(clippy::cast_possible_wrap)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::redundant_pub_crate)]
#![allow(clippy::struct_excessive_bools)]
#![allow(clippy::struct_field_names)]
#![allow(clippy::wildcard_imports)]
#![allow(clippy::enum_glob_use)]
#![allow(clippy::if_not_else)]
#![allow(clippy::implicit_hasher)]
#![allow(clippy::iter_not_returning_iterator)]
#![allow(clippy::let_underscore_untyped)]
#![allow(clippy::manual_let_else)]
#![allow(clippy::map_unwrap_or)]
#![allow(clippy::missing_const_for_fn)]
#![allow(clippy::needless_continue)]
#![allow(clippy::needless_raw_string_hashes)]
#![allow(clippy::needless_return)]
#![allow(clippy::option_if_let_else)]
#![allow(clippy::redundant_closure_for_method_calls)]
#![allow(clippy::redundant_else)]
#![allow(clippy::redundant_field_names)]
#![allow(clippy::redundant_static_lifetimes)]
#![allow(clippy::trivially_copy_pass_by_ref)]
#![allow(clippy::uninlined_format_args)]
#![allow(clippy::unnecessary_wraps)]
#![allow(clippy::unused_async)]
#![allow(clippy::used_underscore_items)]
#![allow(clippy::naive_bytecount)]
#![allow(clippy::sliced_string_as_bytes)]
#![allow(clippy::nonminimal_bool)]
#![allow(clippy::doc_lazy_continuation)]
#![allow(clippy::unnecessary_get_then_check)]
#![allow(clippy::match_wildcard_for_single_variants)]
#![allow(clippy::format_push_string)]
#![allow(clippy::single_match_else)]
#![allow(dead_code)]
#![allow(clippy::drop_non_drop)]

pub mod analysis_options;
mod budget;
pub mod cancel;
pub mod context;
mod cycle;
mod deps;
pub mod event;
pub mod l1;
pub mod pipeline;
pub mod query;
pub mod reachability;
pub mod scheduler;
pub mod sdk_extension_faces;
pub mod sdk_faces_gen;
mod sdk_units;
pub mod semdiag;
pub mod state;
pub mod store;
mod warm;

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use dartq_diagnostics::{Diagnostic, DiagnosticType};
use dartq_index::{FileCapture, LibraryIndex};
use dartq_language::{FeatureSet, LanguageVersion};
use dartq_package::PackageTable;
use dartq_pub::{PackageConfig, PubError};
use dartq_sdk::SdkSnapshot;
use dartq_snapshot::{
    Entry, EntryKey, GenerationHeader, RemapTables, SNAPSHOT_FORMAT_VERSION, SaveError, Snapshot,
    SnapshotStore,
};
use dartq_source::{
    FileId, FileTable, LineIndex, MemorySourceStore, MmapSourceStore, OpenError,
    PooledMappedSourceStore, PooledSourceStore, SourceStore, SourceText, StringTable,
    saturate_slot_u32,
};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use thiserror::Error;

pub use cancel::{CancellationToken, Cancelled};
pub use context::{ContextConfig, ContextId, ContextKey, OverlayChange, Runtime};
pub use dartq_source::{ContentPool, MappedContentPool};
pub use deps::{ImportReach, import_reach};
pub use event::{EngineEvent, RevalidateGate};
pub use query::{
    CompletionAnswer, CompletionItem, CompletionOrigin, DeclHit, DeclKind, PositionAnswer, RefHit,
    RefKind, ReferenceKind, SymbolAnswer, UseHit,
};
pub use reachability::Reachability;
pub use scheduler::{DrainReport, Task, Tier};
pub use state::persist::PersistedFacts;
pub use state::persist::{
    AnswerAim, AnswerFace, AnswerMiss, AnswerProbe, AnswerShape, AnswerStamp, AnswerSummary,
    envelope_key,
};
pub use state::{DirectiveFacts, DirectiveKind, FeatureGrants, LibraryId, ScannedFace, UnitFacts};
pub use warm::{WarmStats, WarmStep};

pub use budget::MemoryStatus;

/// The default SDK target segment (`libraries.json` panel) `dart:` URI
/// resolution dispatches against — the `dart analyze` posture. Every
/// [`EngineConfig`] constructor spells it unless the context selects
/// otherwise; the constant is the single source of the default.
pub const DEFAULT_TARGET: &str = "vm";

/// The warm-start staging map's per-ingest entry cap. One staged payload is
/// the persisted facts face, 2–4 KB owned bytes (est., the memory audit's
/// F8 band), so the cap holds the staging map to ≈ 0.25–0.5 GB even for a
/// pathological snapshot — an earlier bound than the armed memory budget's
/// 2 GiB tier-3 ladder. A 10⁵-identity workspace (99,598 entries at the
/// measured face) stages whole; identities past the cap skip staging and
/// their files cold-recompute — staging is an accelerator, so the output
/// face is byte-identical either way. Head entries win (snapshot order =
/// the saving pass's path order), keeping the pick deterministic.
const WARM_START_STAGING_CAP: usize = 1 << 17;

/// Discovery's load chunk in files: one chunk's read results are in flight
/// at a time, each chunk enqueued before the next loads. Sized to keep
/// every worker busy across ~128 32-path normalization slices while the
/// result vector (text lease + LOC + normalized path, ~80 B/row plus the
/// path) stays ~1 MB; the texts themselves live in the pending overlay
/// until apply regardless of chunking.
const DISCOVERY_LOAD_CHUNK: usize = 4096;

/// Everything immutable across the engine's lifetime: the M1 slice
/// of the six context fields — store, SDK, packages — plus the pub
/// config + config directory the URI-resolution table derives from. The
/// fork dimensions the context salt pins (#482) — target segment, declared
/// variables — are first-class fields (#483) and ride the config into the
/// context key.
//
// The declared-variables map is the face (its FxHasher is part of the
// engine's identity, not a generalization axis).
pub struct EngineConfig {
    /// Content-addressed byte storage. The engine takes ownership of the
    /// store handle; byte-level sharing across engines/contexts is opt-in
    /// through one [`ContentPool`] ([`pooled_memory_store`]): stores wired
    /// to the same pool hold every distinct content exactly once between
    /// them — the multi-context store face (the shared content store,
    /// the M3 note this field's doc drafted). The handle itself stays
    /// per-engine, so reads keep the zero-copy `get` contract and each
    /// engine's own amortized GC path. [`memory_store`] is the standalone
    /// default.
    pub store: Box<dyn SourceStore + Send + Sync>,
    /// SDK snapshot; loading hard-errors on a crippled SDK before
    /// construction (dartq-sdk doc).
    pub sdk: SdkSnapshot,
    /// Package identity table over one resolution; carries the
    /// per-package language versions the engine derives per-file feature
    /// sets from.
    pub packages: PackageTable,
    /// The parsed `package_config.json` the identity table was built from —
    /// the URI-resolution face re-derives its lib-dir index from it.
    pub pub_config: Arc<PackageConfig>,
    /// The directory holding `package_config.json` (normally `.dart_tool/`).
    pub config_dir: PathBuf,
    /// The nested self-resolved context roots the assembly's workspace walk
    /// discovered (canonical dirs carrying their own `pubspec.yaml` +
    /// `.dart_tool/package_config.json` — the oracle's separate-context-root
    /// trigger). The merged [`Self::pub_config`] keeps only one entry per
    /// package name, so same-named sibling roots never survive as entries;
    /// this list is where every root still exists, and the URI table builds
    /// one package universe per root for spelling and `package:` resolution.
    /// Empty on the common single-root shape — the flat table then spells
    /// and resolves byte-identically.
    pub context_roots: Vec<PathBuf>,
    /// The semantic diagnostics plug point (#120/#121); `None` keeps the
    /// engine's syntax + URI-layer set (under-reporting contract).
    pub semdiag: Option<Arc<dyn SemanticDiagnoser>>,
    /// The SDK target segment `dart:` URI resolution dispatches against
    /// (the `libraries.json` panel — `vm`, `js`, …). [`DEFAULT_TARGET`]
    /// (`vm`) preserves the `dart analyze` posture; the per-context value
    /// forks both the context key and the snapshot generation salt.
    pub target: String,
    /// Declared variables (`-D name=value`) the conditional-import
    /// (configurable URI) directives evaluate against. Empty by default —
    /// the no-`-D` oracle context under which every configurable directive
    /// resolves its primary URI; the per-context value forks both the
    /// context key and the snapshot generation salt.
    pub declared_variables: FxHashMap<String, String>,
    /// The CLI `--enable-experiment` flags (#938) — the context-level
    /// feature base every package file's feature set starts from; an
    /// options chain declaring its own `enable-experiment` section replaces
    /// it for that subtree (the official `_applyEnableExperiments`
    /// assignment). Raw spellings; unknown names are the CLI's usage tier,
    /// expired ones decode to nothing (the official expiry posture). Empty
    /// by default — the no-flag oracle context.
    pub experiments: Vec<String>,
}

/// Engine construction and explicit-API failures.
#[derive(Debug, Error)]
pub enum EngineError {
    /// `remove_file` of a path the engine never interned and does not
    /// track (deliberate deviation from the official silent no-op:
    /// dartq reports explicitly).
    #[error("unknown path: {0}")]
    UnknownPath(PathBuf),
    /// Runtime addressing of a context that is not open: never opened,
    /// already closed, or a recycled id.
    #[error("unknown context: {0}")]
    UnknownContext(ContextId),
    /// The pub package config cannot back the URI-resolution table
    /// (dartq-pub's shared `resolve` face rejected it: a broken `rootUri`,
    /// duplicate names, a name outside the reader grammar, or a
    /// `packageUri` escaping its root).
    #[error("package config unusable: {0}")]
    PackageConfig(#[from] PubError),
}

/// The analysis driver.
pub struct Engine {
    state: state::EngineState,
    graph: Option<pipeline::ResolvedGraph>,
    semdiag: Option<Arc<dyn SemanticDiagnoser>>,
    /// The captured pubspecs' mtimes at capture time — the read guard for
    /// [`Engine::capture_pubspecs`]: a pubspec is re-read only when its
    /// mtime moved since the last capture.
    pubspec_mtimes: FxHashMap<PathBuf, SystemTime>,
    /// The captured Android manifests' mtimes at capture time — the read
    /// guard for the `<pkg>/android/AndroidManifest.xml` mount
    /// [`Engine::capture_pubspec_at`] runs beside each pubspec (the
    /// oracle's driver walks every `AndroidManifest.xml` under the
    /// analysis roots the same way it walks pubspecs —
    /// `analyzer_cli/lib/src/driver.dart` :346, `_collectFiles`
    /// :427-448). The pass emits only when the governing options enable
    /// `analyzer.optional-checks.chrome-os-manifest-checks`.
    manifest_mtimes: FxHashMap<PathBuf, SystemTime>,
    /// The discovery loads' disk stamps (mtime, size) by normalized path —
    /// the read guard for [`Engine::refresh_workspace`] (#2596): a source
    /// is re-read only when its stamp moved since the last load. Seeded by
    /// [`Engine::discover_workspace`] and kept current by every refresh
    /// load and removal. A filesystem that reports no mtime records
    /// `None` and the file re-reads every pass (the pubspec guard's
    /// posture).
    source_stamps: FxHashMap<PathBuf, Option<(SystemTime, u64)>>,
    /// The assembly's config directory (normally `.dart_tool/` under the
    /// workspace root) — the context root the snapshot generation salt
    /// folds. A pubspec-less workspace's package table is empty, so this
    /// is the header dimension keeping two byte-identical bare trees on
    /// distinct generations (#2274): same path, same salt; a different
    /// tree forks.
    context_root: PathBuf,
    /// The nested-pubspec scan's already-probed directories, tagged with
    /// the residency epoch their scan covered (the generation-tag memo —
    /// the moving counter is [`state::EngineState::residency_epoch`]). A
    /// directory is probed once per engine, so a daemon turn's cost is
    /// O(new dirs), not O(workspace); a pubspec created later in an
    /// already-scanned directory is picked up by the next fresh run (the
    /// oracle's own workspace discovery snapshots per context build the
    /// same way).
    pubspec_dirs_scanned: FxHashMap<PathBuf, u64>,
    /// The residency epoch the nested-pubspec scan last covered. A turn
    /// whose [`state::EngineState::residency_epoch`] still equals this
    /// grew no new resident files, so it cannot surface an unscanned
    /// directory — the turn's whole resident-set walk is skipped in O(1).
    nested_scan_epoch: u64,
    /// Test instrumentation: how many scan passes actually ran (the gate
    /// opened). The warm-turn pin asserts it stays put.
    #[cfg(test)]
    nested_scan_passes: u32,
}

impl Engine {
    /// Binds the context. `dart:` URIs resolve against the config's target
    /// segment ([`EngineConfig::target`], [`DEFAULT_TARGET`] when unset) and
    /// conditional directives against [`EngineConfig::declared_variables`].
    ///
    /// # Errors
    ///
    /// [`EngineError::PackageConfig`] when the config cannot back the
    /// URI-resolution table.
    pub fn new(config: EngineConfig) -> Result<Self, EngineError> {
        let semdiag = config.semdiag;
        let state = state::EngineState::new(
            config.packages,
            &config.pub_config,
            &config.config_dir,
            &config.context_roots,
            config.sdk,
            config.store,
            config.target,
            config.declared_variables,
            &config.experiments,
        )?;
        Ok(Self {
            state,
            graph: None,
            semdiag,
            context_root: config.config_dir,
            pubspec_mtimes: FxHashMap::default(),
            manifest_mtimes: FxHashMap::default(),
            source_stamps: FxHashMap::default(),
            pubspec_dirs_scanned: FxHashMap::default(),
            nested_scan_epoch: 0,
            #[cfg(test)]
            nested_scan_passes: 0,
        })
    }

    /// Arms (or disarms) the memory-budget runtime. A limit
    /// turns on sampled-RSS accounting at the phase and library boundaries
    /// of every later [`Self::analyze`]: over budget, the engine descends
    /// the degradation ladder one tier per boundary — shedding
    /// documented-recomputable caches and reporting each step as a
    /// `dartq/memory_degraded` diagnostic — while diagnostics stay
    /// complete at every tier. `None` (the default) short-circuits every
    /// check: the sampler never runs and the output face is byte-identical
    /// to an unbudgeted run.
    pub fn set_memory_limit(&mut self, limit_mib: Option<u64>) {
        self.state.budget = limit_mib.map(budget::MemoryBudget::new);
    }

    /// Arms (or disarms) the `--trace-events` JSONL sink: every
    /// later apply/analyze appends one JSON object per engine event —
    /// stable taxonomy names, stable field order, flushed per event so a killed CI
    /// run keeps its tail. `None` (the default) constructs nothing and the
    /// output face is byte-identical to an untraced run.
    pub fn set_trace_sink(&mut self, sink: Option<event::TraceSink>) {
        self.state.trace = sink;
    }

    /// Drops the standing condensation and marks the structure dirty, so
    /// the next analyze re-derives it wholesale — every cycle folds fresh,
    /// the pre-salvage shape. The rebuilt values are
    /// byte-identical either way (the salvage moves fold cost only), which
    /// makes this the wholesale baseline the incremental benchmarks A/B the
    /// salvaged curve against.
    /// Calling it outside that measurement posture is meaningless: the
    /// mapping is pure derived data, rebuilt at the structure gate.
    #[doc(hidden)]
    pub fn clear_condensation(&mut self) {
        self.state.condensation = crate::cycle::Condensation::default();
        self.state.structure_dirty = true;
    }

    /// Arms (or re-arms) the L3 content-addressed store: the
    /// persistent, cross-session global under `config.root` that every
    /// later apply batch's changed contents persist into (write batch =
    /// puts, then flush — journal append + amortized compaction + cap
    /// enforcement). Opening
    /// degrades gracefully — a torn manifest rebuilds by mtime and never
    /// blocks startup — so the only failure is a store directory that
    /// cannot exist; a caller that treats that as a warning keeps
    /// analyzing disarmed. Re-arming replaces the handle (flush the old
    /// store through [`Self::content_store_mut`] first if its books carry
    /// unsaved pins).
    ///
    /// # Errors
    ///
    /// [`store::StoreError::CreateDir`] when the store directory cannot
    /// exist.
    pub fn open_content_store(
        &mut self,
        config: &store::StoreConfig,
    ) -> Result<(), store::StoreError> {
        self.state.l3 = Some(store::ContentStore::open(config)?);
        Ok(())
    }

    /// The armed L3 store, read-only face (`None` when disarmed — the
    /// default): lookups, blob reads, and the observability counters the
    /// daemon's diagnostics assemble over.
    #[must_use]
    pub fn content_store(&self) -> Option<&store::ContentStore> {
        self.state.l3.as_ref()
    }

    /// The armed L3 store, mutating face (`None` when disarmed): the
    /// daemon's reference-counting surface — [`store::ContentStore::retain`]
    /// pins a workspace's contents against eviction,
    /// [`store::ContentStore::release`] drops the pin when the workspace
    /// closes, and a final [`store::ContentStore::flush`] persists the
    /// pins.
    pub fn content_store_mut(&mut self) -> Option<&mut store::ContentStore> {
        self.state.l3.as_mut()
    }

    /// Batch probe of persisted lint rows (#4205): one read per
    /// `(content, fingerprint)` pair — the lints layer's row identity, the
    /// same pair its in-process memo keys on — answered from the L3 store
    /// under `state::persist::lint_rows_key` (the fork dimensions the
    /// fingerprint cannot see are folded engine-side, once per call). The
    /// payload bytes are the lints layer's own encoding; `None` per
    /// position when the store is disarmed, holds no entry, or the read
    /// fails (a miss, never an error — the cache is an accelerator).
    pub fn lint_rows_probe(
        &self,
        keyed: &[(dartq_source::ContentId, u64)],
    ) -> Vec<Option<Vec<u8>>> {
        let Some(store) = self.state.l3.as_ref() else {
            return vec![None; keyed.len()];
        };
        let build = state::persist::analyzer_build();
        let grants = self.state.feature_grants.fingerprint();
        let packages = state::persist::package_graph_fingerprint(&self.state.packages);
        keyed
            .iter()
            .map(|&(content, fingerprint)| {
                let key =
                    state::persist::lint_rows_key(build, grants, packages, content, fingerprint);
                store.read(&key).ok()
            })
            .collect()
    }

    /// Persists lint rows into the L3 store (#4205): one batch put of the
    /// `(content, fingerprint, payload)` triples under the same keys
    /// [`Self::lint_rows_probe`] reads (idempotent — an entry already in
    /// the books only refreshes its touch), then one flush. A disarmed
    /// store is a no-op.
    pub fn lint_rows_persist(&mut self, rows: &[(dartq_source::ContentId, u64, Vec<u8>)]) {
        let Some(store) = self.state.l3.as_mut() else {
            return;
        };
        let build = state::persist::analyzer_build();
        let grants = self.state.feature_grants.fingerprint();
        let packages = state::persist::package_graph_fingerprint(&self.state.packages);
        let batch: Vec<(dartq_source::ContentId, &[u8])> = rows
            .iter()
            .map(|&(content, fingerprint, ref payload)| {
                (
                    state::persist::lint_rows_key(build, grants, packages, content, fingerprint),
                    payload.as_slice(),
                )
            })
            .collect();
        if batch.is_empty() {
            return;
        }
        store.put_known_batch(&batch);
        store.flush();
    }

    /// Probes the answered-turn record for `shape` (#4243): derives the
    /// envelope key ([`state::persist::envelope_key`], the single
    /// derivation point — the daemon turn cache reads the same spelling),
    /// reads the sidecar, compares the caller's read-time stamp set, and
    /// serves the stored blob on equality. Any leg's failure is
    /// [`AnswerProbe::Miss`] — the caller takes today's full path
    /// unchanged (the pure-accelerator contract; nothing here can change
    /// an answer, only skip re-deriving one already rendered under
    /// pinned-equal inputs).
    ///
    /// The stamps arrive as a parameter, not a fresh walk, by design: the
    /// record pins the tree as the *rendering run read it*, so the caller
    /// captures once ([`Self::stat_workspace`]) before the run and hands
    /// the same set to this probe and to [`Self::persist_answer`] — a
    /// post-render capture could otherwise stamp an edit the bytes never
    /// saw and serve stale rows forever.
    pub fn probe_answer(
        &mut self,
        shape: &state::persist::AnswerShape,
        stamps: &[(PathBuf, state::persist::AnswerStamp)],
    ) -> state::persist::AnswerProbe {
        let miss = |engine: &mut Self, reason: state::persist::AnswerMiss| {
            if let Some(sink) = engine.state.trace.as_mut() {
                sink.answer_miss(reason.key());
            }
            state::persist::AnswerProbe::Miss(reason)
        };
        let Some(store) = self.state.l3.as_ref() else {
            return miss(self, state::persist::AnswerMiss::NoStore);
        };
        let key = state::persist::envelope_key(
            &self.snapshot_header(),
            self.state.feature_grants.fingerprint(),
            shape,
        );
        match probe_answer_at(store.root(), &key, stamps) {
            state::persist::AnswerProbe::Hit { bytes, summary } => {
                if let Some(sink) = self.state.trace.as_mut() {
                    sink.answer_hit(&key);
                }
                state::persist::AnswerProbe::Hit { bytes, summary }
            }
            state::persist::AnswerProbe::Miss(reason) => miss(self, reason),
        }
    }

    /// Persists the answered-turn record (#4243): files the rendered
    /// bytes into the content store (content-addressed — an unchanged
    /// answer writes zero bytes) and rewrites the mutable sidecar beside
    /// them under the envelope key. The stamps are the caller's read-time
    /// capture (see [`Self::probe_answer`]); a disarmed store or a failed
    /// write is a silent no-op — a future miss, never an error (the
    /// accelerator posture).
    pub fn persist_answer(
        &mut self,
        shape: &state::persist::AnswerShape,
        stamps: Vec<(PathBuf, state::persist::AnswerStamp)>,
        rendered: &[u8],
        summary: state::persist::AnswerSummary,
    ) {
        let key = state::persist::envelope_key(
            &self.snapshot_header(),
            self.state.feature_grants.fingerprint(),
            shape,
        );
        let Some(store) = self.state.l3.as_mut() else {
            return;
        };
        let blob = store.put(rendered);
        store.flush();
        let Some(sidecar) = state::persist::encode_answer(&state::persist::AnsweredRecord {
            version: state::persist::ANSWER_RECORD_VERSION,
            blob: blob.to_string(),
            stamps,
            summary,
        }) else {
            return;
        };
        let path = store::answer_record_path(store.root(), &key);
        let _ = store::write_answer_record(&path, &sidecar);
    }

    /// Records a face the v1 gates refused before any probe ran: the
    /// trace taxonomy's `gated-*` rows — the reason key is
    /// the caller's own (`gated-plugins`, `gated-overlay`, …), spelled
    /// whole at the call site.
    pub fn answer_gated(&mut self, reason: &'static str) {
        if let Some(sink) = self.state.trace.as_mut() {
            sink.answer_miss(reason);
        }
    }

    /// The reachability inputs' workspace epoch (#4205): an
    /// order-independent fold of every resident file's content id — the
    /// identity of everything the per-declaration reachability map derives
    /// from. The lint rows that mount the map (`unreachable_from_main`)
    /// read a workspace-global face no per-file key can pin, so the lints
    /// layer folds this epoch into their identity: any content move
    /// anywhere in the workspace re-keys exactly the rule-enabled files'
    /// rows. Commutative (wrapping add of per-id hashes), so the fold is a
    /// pure function of the resident content set — equal workspaces epoch
    /// equally across processes.
    #[must_use]
    pub fn lint_reachability_epoch(&self) -> u64 {
        use std::hash::Hasher;
        let mut sum = 0u64;
        for facts in self.state.residency.values() {
            let mut h = rustc_hash::FxHasher::default();
            h.write(facts.content.as_bytes());
            sum = sum.wrapping_add(h.finish());
        }
        sum
    }

    /// The last completed analyze turn's library counts (#4205): libraries
    /// recomputed by the turn, and live libraries served from a standing
    /// run — a recorded result the reuse gate kept, a replayed
    /// `PersistedLibraryRun`, or a clean target. The honest per-turn pair
    /// the metrics faces report (the event stream's `LibraryAnalyzed`
    /// cache hits fire for asked-for targets only, so a pure-replay turn
    /// — zero recomputed, every library served — reports zeros there).
    #[must_use]
    pub fn last_analyze_stats(&self) -> (usize, usize) {
        self.state.turn_stats
    }

    /// Enqueues a content override. Only touches the pending overlay — no
    /// derived state is invalidated here. Interns `path` if new and returns
    /// its `FileId`. Last write per path wins; `set_content` then
    /// `remove_file` before apply nets to a no-op for that path.
    ///
    /// The bytes decode as UTF-8 eagerly (the whole pipeline downstream is
    /// `&str`); bytes that are not UTF-8 set the empty text. Oracle parity:
    /// the analyzer read layer (`FileContentCache._read`,
    /// `pkg/analyzer/lib/src/dart/analysis/file_content_cache.dart`) decodes
    /// strictly and on any decode failure marks the file nonexistent
    /// (`exists = false`, empty content) — an undecodable file contributes
    /// zero diagnostics, and a URI naming it does not exist. Probed on
    /// 3.11.6, 3.12.2 and 3.13.7: a UTF-16 file (either byte order) and a
    /// stray FF byte in a comment both yield zero rows, and an import,
    /// export or part of either reports `uri_does_not_exist`. The workspace
    /// walk loads no such file ([`dartq_source::OpenError::Undecodable`]),
    /// and the URI resolver counts it absent on disk
    /// ([`dartq_source::is_undecodable`]); content set here is resident
    /// all the same (an overlay the disk does not hold).
    ///
    /// Exactly one leading UTF-8 BOM is dropped before decode (oracle
    /// read-layer parity: the analyzer read path strips it before scanning,
    /// so all spans are relative to the stripped text). A second BOM is
    /// content and reaches the scanner as an ordinary U+FEFF.
    pub fn set_content(&mut self, path: &Path, bytes: &[u8]) -> FileId {
        self.set_source(path, SourceText::canonical(bytes))
    }

    /// Enqueues pre-canonicalized text (the overlay face): `text` is already
    /// the engine's canonical form — one leading BOM stripped, bytes that
    /// are not UTF-8 the empty text — and is stored as-is, with no second decode (a
    /// leading BOM in already-canonical text stays content). The lease's
    /// content id is the identity residency derives on apply.
    pub(crate) fn set_source(&mut self, path: &Path, text: SourceText) -> FileId {
        let file = self.state.files.intern(path);
        self.queue_source(file, text);
        file
    }

    /// [`Engine::set_source`] with the path normalization computed by the
    /// caller (`normalized == dartq_source::normalize_path(path)`): the
    /// discovery batch derives it on the read fan-out, so the serial id pass
    /// pays no `realpath`.
    fn set_source_normalized(&mut self, path: &Path, normalized: PathBuf, text: SourceText) {
        let file = self.state.files.intern_normalized(path, normalized);
        self.queue_source(file, text);
    }

    fn queue_source(&mut self, file: FileId, text: SourceText) {
        if !self.state.pending.contains_key(&file) {
            self.state.pending_order.push(file);
        }
        self.state
            .pending
            .insert(file, state::PendingChange::Set(text));
    }

    /// Enqueues a removal. Unknown path — never interned and not pending —
    /// is an explicit error (official `changeFile` silently no-ops; dartq
    /// reports explicitly).
    ///
    /// # Errors
    ///
    /// [`EngineError::UnknownPath`] when the path is neither pending nor
    /// resident.
    pub fn remove_file(&mut self, path: &Path) -> Result<(), EngineError> {
        if let Some(file) = self.state.files.try_file_id(path) {
            if !self.state.pending.contains_key(&file) {
                self.state.pending_order.push(file);
            }
            self.state
                .pending
                .insert(file, state::PendingChange::Remove);
            return Ok(());
        }
        Err(EngineError::UnknownPath(path.to_path_buf()))
    }

    /// Records the session live-path ceiling trip (#1887): one residency
    /// degrade row naming the ceiling, anchored at `anchor` — the refused
    /// batch's representative path. A path the session never interned is
    /// interned for the row's anchor only: an id, never content or
    /// residency, so the refusal stays a refusal. At-most-once emission is
    /// the caller's discipline (the daemon trips the row once per session);
    /// the log's (file, face) dedup holds regardless.
    pub fn note_live_path_ceiling(&mut self, anchor: &Path) {
        let file = self
            .state
            .files
            .try_file_id(anchor)
            .unwrap_or_else(|| self.state.files.intern(anchor));
        self.state.residency_degrades.record_ceiling(file);
    }

    /// Barrier: drains the pending queue and runs the L1 cascade
    ///. Events fire only for a non-empty queue.
    pub fn apply_pending(&mut self, on_event: &mut dyn FnMut(EngineEvent)) -> AffectedReport {
        let outcome = l1::apply(&mut self.state, on_event);
        pipeline::flush_l3(&mut self.state, &outcome.changed);
        // The batch's moved files join the structure gate's refresh input:
        // an out-of-analyze apply leaves the analyze's own applied sets
        // empty, and without this record the gate would reuse a standing
        // graph that lacks the batch's formed libraries (the daemon's
        // write face — every overlay apply lands here). Relinked residents
        // ride the same accumulator: their facts rewrote inside the apply,
        // and a resolved-target FileId flip moves the folded digest face.
        self.state
            .structure_changed
            .extend(outcome.changed.iter().copied());
        self.state
            .structure_changed
            .extend(outcome.relinked.iter().copied());
        self.state
            .structure_removed
            .extend(outcome.removed.iter().copied());
        AffectedReport {
            changed: outcome.changed,
            removed: outcome.removed,
            invalidated: outcome.invalidated,
        }
    }

    /// Phase 1: [`Self::apply_pending`]. Phase 2: recompute dirty libraries
    /// in import-edge topological order; clean libraries keep cached
    /// results. Returns the merged diagnostic set of every live library,
    /// canonically sorted (path bytes, offset, code name) — the superset the
    /// incremental-equals-full oracle contract needs (deviation note in
    /// engine-api-spec: the drafted per-`targets` return cannot satisfy the
    /// byte-equality arm). The owned twin of [`Self::analyze_shared`]:
    /// the same pipeline, the rows cloned out of the standing buffer.
    ///
    /// # Targeted turns (#4234)
    ///
    /// A non-empty `targets` set is a *file-aim* turn: the cross-session
    /// replay adopts only the libraries owning the target files (and the
    /// pipeline recomputes only them), so the returned set covers the
    /// targets' libraries — every other library defers to the next
    /// untargeted call, where it recomputes/replays and the full set
    /// returns. The rows are exactly the full turn's rows for those
    /// files (a file's rows live in its owning library's run), which is
    /// what a file-aim caller's `covered` filter would keep; the
    /// workspace-level faces (analysis-options issues, pubspec rows) are
    /// never sliced. An empty set keeps the full-turn contract above.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when a checkpoint fired: completed libraries keep their
    /// cached results, the rest stay dirty.
    pub fn analyze(
        &mut self,
        targets: &[FileId],
        on_event: &mut dyn FnMut(EngineEvent),
        cancel: &CancellationToken,
    ) -> Result<Vec<Diagnostic>, Cancelled> {
        self.capture_pubspecs();
        // The cross-session run cache (#4199): a staged snapshot replays
        // its stored library runs before the pipeline head (the apply the
        // head would run anyway, then adoption into `results`), and every
        // completed run persists after — also on `Err(Cancelled)`, whose
        // completed units are whole results worth keeping. A file-aim turn
        // slices that replay to the target libraries (#4234).
        let targeted = self.state.replay_library_runs(on_event, targets);
        let analyzed = pipeline::analyze(
            &mut self.state,
            &mut self.graph,
            self.semdiag.as_deref(),
            targets,
            on_event,
            cancel,
        );
        // A targeted turn's standing merge covers the aim alone: dropping
        // it keeps a later untargeted turn on the full-merge path instead
        // of splicing onto a partial buffer.
        if targeted {
            self.state.merged = None;
        }
        self.state.persist_library_runs();
        let mut diagnostics = analyzed?.as_ref().clone();
        self.capture_nested_pubspecs();
        // The settle's arming point (#2739): a completed analyze arms the
        // `Tier::Background` warm lane — O(1), the plan's items
        // materialize at the first `warm_step`. A cancelled run skipped
        // the `?` above, so a partial settle arms nothing.
        self.state.arm_warm();
        let mut rows = self.option_issue_rows();
        rows.extend(self.validator_issue_rows());
        rows.extend(self.text_direction_rows());
        if !rows.is_empty() {
            // The engine rows leave the pipeline canonically sorted; the
            // merged set stays canonical for the rows' (rare, cold) addition.
            diagnostics.extend(rows);
            diagnostics.sort_by(|a, b| pipeline::compare_canonical(&self.state.files, a, b));
        }
        Ok(self.apply_severity_options(diagnostics))
    }

    /// The shared-output twin of [`Self::analyze`] (#1387): the identical
    /// contract and faces — including the targeted-turn contract on
    /// `targets` (#4234) — with the merged rows handed over as one
    /// refcounted `Arc<Vec<Diagnostic>>` instead of an owned clone. A cycle
    /// in which no contributor re-analyzed — the interactive keystroke's
    /// dominant shape — returns a bump on the standing buffer, so the
    /// per-cycle cost no longer carries a clone per diagnostic row; the
    /// holding caller keeps the rows valid across cycles and gives that up
    /// only at the next rebuild that cannot move them (the splice's
    /// full-merge arm). The options-file and severity faces run exactly as
    /// in [`Self::analyze`]; when neither has anything to apply (the common
    /// case) the Arc returns untouched.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when a checkpoint fired: completed libraries keep their
    /// cached results, the rest stay dirty.
    pub fn analyze_shared(
        &mut self,
        targets: &[FileId],
        on_event: &mut dyn FnMut(EngineEvent),
        cancel: &CancellationToken,
    ) -> Result<Arc<Vec<Diagnostic>>, Cancelled> {
        self.capture_pubspecs();
        // #4199/#4234, as in [`Self::analyze`]: replay the staged
        // generation's stored runs ahead of the pipeline head (sliced to
        // the target libraries on a file-aim turn), persist the completed
        // ones behind it (cancelled runs keep their finished units too).
        let targeted = self.state.replay_library_runs(on_event, targets);
        let analyzed = pipeline::analyze(
            &mut self.state,
            &mut self.graph,
            self.semdiag.as_deref(),
            targets,
            on_event,
            cancel,
        );
        if targeted {
            self.state.merged = None;
        }
        self.state.persist_library_runs();
        let shared = analyzed?;
        self.capture_nested_pubspecs();
        // The settle's arming point (#2739), as in [`Self::analyze`].
        self.state.arm_warm();
        let mut rows = self.option_issue_rows();
        rows.extend(self.validator_issue_rows());
        rows.extend(self.text_direction_rows());
        if rows.is_empty() && !self.severity_overrides_present() {
            return Ok(shared);
        }
        let mut diagnostics = shared.as_ref().clone();
        if !rows.is_empty() {
            diagnostics.extend(rows);
            diagnostics.sort_by(|a, b| pipeline::compare_canonical(&self.state.files, a, b));
        }
        Ok(Arc::new(self.apply_severity_options(diagnostics)))
    }

    /// Captures the workspace's pubspec files for the pubspec lint face
    /// (#434): the root package's and every workspace member's
    /// `pubspec.yaml` joins the file table with text and line index held
    /// beside it (the options-file shape — reported rows resolve positions
    /// through the [`Engine::content`]/[`Engine::line_index`] fallbacks,
    /// never through Dart residency). Guarded by mtime: one stat per
    /// package per pass, one read per pubspec whose mtime actually moved
    /// since the last capture, so the captured text is still the analyzed
    /// one and the lint stage scans exactly these bytes (a failed read
    /// records no mtime, so it retries the next pass — the pre-guard
    /// posture for that file). The nested package boundaries join through
    /// [`Self::capture_nested_pubspecs`], after the pass that makes their
    /// files resident.
    fn capture_pubspecs(&mut self) {
        let table = &self.state.packages;
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(root) = table.root().and_then(|name| table.get(name.as_str())) {
            dirs.push(root.root.clone());
        }
        if let Some(members) = table.workspace_members() {
            dirs.extend(members.iter().filter_map(|name| {
                table
                    .get(name.as_str())
                    .map(|identity| identity.root.clone())
            }));
        }
        for dir in dirs {
            self.capture_pubspec_at(&dir);
        }
    }

    /// Captures the nested package boundaries' pubspecs for the pubspec
    /// lint face: a folder-local `pubspec.yaml` under a package root is a
    /// package boundary for everything below it (upstream Dart SDK source,
    /// `pkg/analyzer/lib/src/workspace/pub.dart` `findPackageFor` :341-351
    /// — the workspace walks a file's ancestors for the nearest
    /// folder-local pubspec and roots a package there), and the oracle's
    /// driver lints every `pubspec.yaml` under the analysis roots — the
    /// CLI adds each walked file and the driver's `_kindOf` classifies the
    /// path `FileKind.pubspec`. dartq derives the candidate directories
    /// from the resident files' ancestry (the same universe the analysis
    /// covers) and mounts each boundary's pubspec through the same
    /// mtime-guarded reported-set shape as
    /// [`Self::capture_pubspecs`].
    ///
    /// Runs after the pipeline's apply (residency current), so a fresh
    /// engine's first pass sees the files discovery just made resident.
    /// The pass is gated on residency growth
    /// ([`state::EngineState::residency_epoch`]): only a newly resident
    /// file can surface an unscanned directory, so a turn without growth
    /// — the daemon's warm keystroke — skips the resident-set walk
    /// entirely (O(1)), and a growth turn pays one walk over the resident
    /// set to pick up its new directories. The epoch-tagged per-directory
    /// memo ([`Self::pubspec_dirs_scanned`]) keeps that walk's work at
    /// O(new dirs) — a directory is probed once per engine, never
    /// re-statted.
    fn capture_nested_pubspecs(&mut self) {
        // The epoch gate: no residency growth since the last covered pass
        // means no new directories can exist — the walk below would
        // re-hash every resident path for nothing.
        let epoch = self.state.residency_epoch;
        if epoch == self.nested_scan_epoch {
            return;
        }
        self.nested_scan_epoch = epoch;
        #[cfg(test)]
        {
            self.nested_scan_passes += 1;
        }
        let table = &self.state.packages;
        let mut mounted: FxHashSet<PathBuf> = FxHashSet::default();
        if let Some(root) = table.root().and_then(|name| table.get(name.as_str())) {
            mounted.insert(root.root.clone());
        }
        if let Some(members) = table.workspace_members() {
            mounted.extend(members.iter().filter_map(|name| {
                table
                    .get(name.as_str())
                    .map(|identity| identity.root.clone())
            }));
        }
        // The not-yet-scanned directories, one entry per resident file's
        // parent: the walk below stats each exactly once per engine. The
        // `queued` frontier dedupes at push time — a fresh directory
        // holding many new files queues (and walks its chain) once. It
        // exists only within the growth pass and is bounded by the new
        // directories, never by the resident set.
        let mut to_scan: Vec<PathBuf> = Vec::new();
        {
            let mut queued: FxHashSet<&Path> = FxHashSet::default();
            for file in self.state.residency.keys() {
                let Some(path) = self.state.files.path(*file) else {
                    continue;
                };
                let Some(dir) = path.parent() else {
                    continue;
                };
                if !self.pubspec_dirs_scanned.contains_key(dir) && queued.insert(dir) {
                    to_scan.push(dir.to_path_buf());
                }
            }
        }
        let mut nested: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
        for start in to_scan {
            // The containing package root cuts the walk: everything below
            // it is the boundary search's reach, everything above is the
            // workspace's (the root's own pubspec is already mounted). A
            // bare-floor workspace (`PackageTable::basic` with no self
            // package — the oracle's `BasicWorkspace` over an analyzed
            // directory) attributes no directory to a package, so the walk
            // bound is the analyzed directory itself: the oracle still
            // lints every `pubspec.yaml` under it (the CLI driver walks
            // the whole context root, `analyzer_cli/lib/src/driver.dart`
            // `_collectFiles` :427-448).
            let Some(bound) = self
                .state
                .packages
                .containing(&start)
                .map(|identity| identity.root.clone())
                .or_else(|| {
                    let root = self.state.packages.workspace_root();
                    start.starts_with(root).then(|| root.to_path_buf())
                })
            else {
                continue;
            };
            let mut current = start;
            loop {
                // Membership still decides (a directory is probed once per
                // engine); the recorded tag is the residency epoch this
                // walk covered the directory at.
                if self
                    .pubspec_dirs_scanned
                    .insert(current.clone(), epoch)
                    .is_some()
                {
                    break; // an earlier start scanned this chain's head
                }
                if !mounted.contains(&current) && current.join("pubspec.yaml").is_file() {
                    nested.insert(current.clone());
                }
                let Some(parent) = current.parent() else {
                    break;
                };
                if !parent.starts_with(&bound) {
                    break;
                }
                current = parent.to_path_buf();
            }
        }
        for dir in nested {
            self.capture_pubspec_at(&dir);
        }
    }

    /// The mtime-guarded mount of one directory's `pubspec.yaml` into the
    /// reported set — the body both captures share (the doc on
    /// [`Self::capture_pubspecs`] carries the contract). The sibling
    /// `android/AndroidManifest.xml` mounts through the same guard (the
    /// oracle analyzes it wherever it sits under an analysis root —
    /// `analyzer_cli/lib/src/driver.dart` :346-370); the lint face reads
    /// it back through [`Self::captured_manifests`].
    fn capture_pubspec_at(&mut self, dir: &Path) {
        let path = dir.join("pubspec.yaml");
        if let Ok(modified) = std::fs::metadata(&path).and_then(|meta| meta.modified())
            && self.pubspec_mtimes.get(&path) != Some(&modified)
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            self.pubspec_mtimes.insert(path.clone(), modified);
            let file = self.state.files.intern(&path);
            let index = dartq_source::LineIndex::new(&text);
            self.state
                .reported
                .insert(file, (Arc::from(text.as_str()), index));
        }
        let manifest = dir.join("android").join("AndroidManifest.xml");
        if let Ok(modified) = std::fs::metadata(&manifest).and_then(|meta| meta.modified())
            && self.manifest_mtimes.get(&manifest) != Some(&modified)
            && let Ok(text) = std::fs::read_to_string(&manifest)
        {
            self.manifest_mtimes.insert(manifest.clone(), modified);
            let file = self.state.files.intern(&manifest);
            let index = dartq_source::LineIndex::new(&text);
            self.state
                .reported
                .insert(file, (Arc::from(text.as_str()), index));
        }
    }

    /// Every `pubspec.yaml` the captures mounted — the root package's,
    /// every workspace member's, and every nested package boundary's —
    /// in sorted order. The pubspec lint face's enumeration; the face
    /// reads each back through [`Engine::content`] (a pubspec deleted
    /// after its capture keeps serving its last read text, the same
    /// post-delete posture the resident file set has).
    #[must_use]
    pub fn captured_pubspecs(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self.pubspec_mtimes.keys().cloned().collect();
        paths.sort();
        paths
    }

    /// Every `AndroidManifest.xml` the captures mounted — the package
    /// roots', members', and nested boundaries' `android/` siblings — in
    /// sorted order. The manifest lint face's enumeration; emission stays
    /// gated on the governing options' `chrome-os-manifest-checks` (the
    /// face's judgment, not this one's).
    #[must_use]
    pub fn captured_manifests(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self.manifest_mtimes.keys().cloned().collect();
        paths.sort();
        paths
    }

    /// Builds the options-file self-diagnostics rows (#457): one row per
    /// issue recorded during each distinct loaded file's merge, attributed
    /// to the options file itself (the official reports every options
    /// diagnostic on the initial file — `include_walker.dart` reports
    /// include-chain rows at the initial include span, `parse_model` reports
    /// local rows at their nodes). Every loaded options file is interned on
    /// each call — even the issue-free ones — so the CLI's `undefined_lint`
    /// face can attribute against the same table; callers append the
    /// returned rows and re-sort canonically (the engine rows leave the
    /// pipeline sorted). Rows emit in options-file path order, one row set
    /// per distinct loaded path — locally canonical, never hash order.
    /// The file's own `# ignore:` / `# ignore_for_file:` citations drop
    /// their rows first (the [`YamlIgnores`] face). Empty in the common
    /// case.
    fn option_issue_rows(&mut self) -> Vec<Diagnostic> {
        // Intern every loaded options file once (the CLI's `undefined_lint`
        // face attributes against the same table), keeping the
        // issue-carrying ones keyed by their loaded path.
        let mut loaded: Vec<(FileId, &PathBuf, &analysis_options::AnalysisOptions)> = Vec::new();
        for (root, options) in &self.state.options {
            if options.file_path.as_os_str().is_empty() {
                continue;
            }
            let file = self.state.files.intern(&options.file_path);
            if !options.issues.is_empty() {
                loaded.push((file, root, options));
            }
        }
        // One row set per distinct options-file path, emitted in path order
        // (#1851): entries sharing a load alias to one path, and equal paths
        // from distinct loads tie-break to the lowest governing root — a
        // unique map key, so the winner never depends on hash iteration
        // order.
        loaded
            .sort_unstable_by(|a, b| a.2.file_path.cmp(&b.2.file_path).then_with(|| a.1.cmp(b.1)));
        loaded.dedup_by(|a, b| a.2.file_path == b.2.file_path);
        loaded
            .into_iter()
            .flat_map(|(file, _, options)| {
                // The YAML ignore-comment face over the options file's own
                // text (the `IgnoreInfo.forYaml` filter the oracle's YAML
                // validators run — upstream Dart SDK source,
                // `pkg/analyzer/lib/src/pubspec/pubspec_validator.dart`
                // :80-83, shared with [`Self::validator_issue_rows`] and the
                // CLI's options faces through
                // [`analysis_options::AnalysisOptions::ignored_at`]): a
                // `# ignore:` naming the code on the row's line — or
                // `# ignore_for_file:` anywhere in the file — drops the row
                // before it joins the output.
                let suppression = options
                    .layout()
                    .map(|(text, index)| (YamlIgnores::parse(text), text, index));
                options.issues.iter().filter_map(move |issue| {
                    if let Some((ignores, text, index)) = &suppression {
                        let (line, _) = index.line_col_utf16(text, issue.offset);
                        if ignores.ignored(line, issue.code.name) {
                            return None;
                        }
                    }
                    Some(issue.to_diagnostic(file))
                })
            })
            .collect()
    }

    /// The pubspec/AndroidManifest validator face's rows: every captured
    /// pubspec runs the seven upstream validators
    /// ([`analysis_options::pubspec_issues`]) and every captured
    /// `android/AndroidManifest.xml` runs the manifest validator
    /// ([`analysis_options::manifest_issues`]) — the oracle's engagement
    /// phase, analysis time: the CLI driver validates each walked pubspec
    /// and manifest alongside the Dart files of the same batch (upstream
    /// Dart SDK source, `pkg/analyzer_cli/lib/src/driver.dart` :301-344,
    /// :346-381). Manifest rows gate on the governing options'
    /// `chrome-os-manifest-checks` (driver.dart :358 — the file's own
    /// options, resolved by the same deepest-ancestor rule the severity
    /// face uses), default off (`analysis_options.dart` :54). Each
    /// pubspec's rows pass the `IgnoreInfo.forYaml` suppression face the
    /// same engagement applies (upstream Dart SDK source,
    /// `pkg/analyzer/lib/src/pubspec/pubspec_validator.dart` :80-83; the
    /// manifest branch carries none). Callers append the returned rows and
    /// re-sort canonically; the severity face re-levels them with the rest
    /// of the output (driver.dart :322, :374). Empty in the common case.
    fn validator_issue_rows(&mut self) -> Vec<Diagnostic> {
        let mut rows = Vec::new();
        for path in self.captured_pubspecs() {
            let Some(dir) = path.parent() else { continue };
            let file = self.state.files.intern(&path);
            let Some((text, index)) = self.state.reported.get(&file) else {
                continue;
            };
            let issues = analysis_options::pubspec_issues(text, dir);
            if issues.is_empty() {
                continue;
            }
            let ignores = YamlIgnores::parse(text);
            for issue in issues {
                let (line, _) = index.line_col_utf16(text, issue.offset);
                if ignores.ignored(line, issue.code.name) {
                    continue;
                }
                rows.push(issue.to_diagnostic(file));
            }
        }
        for path in self.captured_manifests() {
            let check_manifest = path
                .ancestors()
                .find_map(|dir| self.state.options.get(dir))
                .and_then(|options| options.chrome_os_manifest_checks)
                .unwrap_or(false);
            if !check_manifest {
                continue;
            }
            let file = self.state.files.intern(&path);
            let Some((text, _)) = self.state.reported.get(&file) else {
                continue;
            };
            for issue in analysis_options::manifest_issues(text, true) {
                rows.push(issue.to_diagnostic(file));
            }
        }
        rows
    }

    /// The Unicode text verifier's rows: every resident Dart file runs
    /// [`analysis_options::text_direction_issues`] — the oracle's
    /// engagement phase, analysis time (the verifier rides every parsed
    /// compilation unit, upstream Dart SDK source,
    /// `pkg/analyzer/lib/src/error/unicode_text_verifier.dart`:17-40), each
    /// row attributed to the Dart file's own `FileId`. The sweep walks the
    /// whole residency every call — the rows are a pure function of current
    /// bytes, so the incremental result equals the full recompute (a
    /// dirty-only walk would drop the untouched files' rows from the
    /// standing output between passes). Each row-carrying file's own
    /// `// ignore:` / `// ignore_for_file:` citations drop its rows first
    /// (the Dart-file [`DartIgnores`] face — the unit filter the oracle's
    /// verifier rows ride, `library_analyzer.dart`:539-563), gated by the
    /// governing `analyzer.cannot-ignore` set. Callers append the returned
    /// rows and re-sort canonically. Empty in the common case (the scan's
    /// pre-pass rejects any file without a flagged code point).
    fn text_direction_rows(&self) -> Vec<Diagnostic> {
        let mut rows = Vec::new();
        for (file, facts) in &self.state.residency {
            let Some(bytes) = self.state.store.get(facts.content) else {
                continue;
            };
            let Ok(text) = std::str::from_utf8(bytes) else {
                continue;
            };
            let issues = analysis_options::text_direction_issues(text);
            if issues.is_empty() {
                continue;
            }
            // The Dart-file ignore face, only for the row-carrying files
            // whose text cites at all (`_filterIgnoredDiagnostics`,
            // upstream Dart SDK source,
            // `pkg/analyzer/lib/src/dart/analysis/library_analyzer.dart`
            // :135, :539-563 — the verifier's rows ride the unit's filter
            // like every Dart-file row): `// ignore:` naming the code on
            // the row's line (a comment alone on its line targets the next)
            // or `// ignore_for_file:` drops the row, unless the governing
            // options' `analyzer.cannot-ignore` set claims the code
            // (:552-555).
            let suppression = if text.contains("ignore:") || text.contains("ignore_for_file:") {
                Some((DartIgnores::parse(text), LineIndex::new(text)))
            } else {
                None
            };
            // The `analyzer.cannot-ignore` gate resolves per row against the
            // file's governing options — a file under no options (or whose
            // governing set lacks the code) keeps its rows suppressible.
            let gate_open = |name: &str| {
                self.state
                    .files
                    .path(*file)
                    .and_then(|path| path.ancestors().find_map(|dir| self.state.options.get(dir)))
                    .is_none_or(|options| options.is_ignorable(name))
            };
            rows.extend(issues.into_iter().filter_map(|issue| {
                if let Some((ignores, index)) = &suppression
                    && gate_open(issue.code.name)
                {
                    let (line, _) = index.line_col_utf16(text, issue.offset);
                    if ignores.ignored(line, issue.code.name, issue.code.dtype) {
                        return None;
                    }
                }
                Some(issue.to_diagnostic(*file))
            }));
        }
        rows
    }

    /// Whether any governing options entry declares an `analyzer.errors`
    /// severity override — the identity gate both output faces take before
    /// re-leveling rows.
    fn severity_overrides_present(&self) -> bool {
        self.state
            .options
            .values()
            .any(|options| options.has_severity_overrides())
    }

    /// Applies the governing `analysis_options` severity face to an output
    /// set: every row is re-leveled or dropped per its file's
    /// `analyzer.errors` overrides ([`analysis_options::AnalysisOptions::processed_severity`],
    /// the official `computeSeverity`). The engine runs this over its own
    /// analyze output (the diagnostics output face) and the lint stage runs
    /// it over its rows, so each output row passes through exactly once.
    ///
    /// Root attribution is the discovery rule: the longest `options`-keyed
    /// package root containing the file's path; a file under no root (an
    /// overlay outside the packages) has no options and keeps its row.
    #[must_use]
    pub fn apply_severity_options(&self, diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
        // The identity fast path: no root declares an `errors` section, so
        // every row's processed severity is its declared one (cannot-ignore
        // gates ignore-comment suppression, not this face).
        if !self.severity_overrides_present() {
            return diagnostics;
        }
        diagnostics
            .into_iter()
            .filter_map(|mut diagnostic| {
                let path = self.state.files.path(diagnostic.file)?;
                // The discovery rule as a lookup: a path prefix is unique
                // per depth, so the deepest ancestor holding loaded
                // options is exactly the longest `options`-keyed root
                // containing the file's path — one hash probe per ancestor
                // level instead of a scan over every root per row.
                let options = path.ancestors().find_map(|dir| self.state.options.get(dir));
                diagnostic.severity = match options {
                    Some(options) => {
                        options.processed_severity(diagnostic.code.name, diagnostic.severity)?
                    }
                    None => diagnostic.severity,
                };
                Some(diagnostic)
            })
            .collect()
    }

    /// The settled per-file feature face (#722): the feature set `file`
    /// analyzes under — the `@dart` override applied, the allowed-experiment
    /// grants merged (`l1::scan_unit`'s settled output) — read from the
    /// scan face the last apply/analyze persisted, never re-derived per
    /// query. `None` when the file is not resident or its face was capped
    /// out of the cache: the caller falls back to its own (package-version)
    /// derivation, the same posture for a file outside the analyzed set.
    #[must_use]
    pub fn settled_features(&self, file: FileId) -> Option<FeatureSet> {
        self.state.settled_face(file).map(|face| face.features)
    }

    /// The settled per-file language version (#1053): the version the
    /// [`Engine::settled_features`] set was derived at — the `@dart`
    /// override when one applies, else the package-derived version. The
    /// lint fan-out mounts it onto the unit for the version-gated rule
    /// registrations. `None` under the same conditions as
    /// [`Engine::settled_features`] (not resident, or the face capped out
    /// of the cache): the caller falls back to its own package/default
    /// derivation.
    #[must_use]
    pub fn settled_version(&self, file: FileId) -> Option<LanguageVersion> {
        self.state.settled_face(file).map(|face| face.version)
    }

    /// The `query symbol` face: every declaration of `name`
    /// across the workspace plus every resolved reference to those
    /// declarations, answered from the maintained index state (the per-file
    /// captures and per-library reference surfaces analyze keeps fresh at
    /// the `LibraryAnalyzed` point — no recapture per query).
    ///
    /// Read-after-write contract: the answer reflects the latest
    /// [`Engine::analyze`] — callers analyze first, and a query never
    /// applies the overlay, re-analyzes, or otherwise mutates derived state
    /// (the only side effect is interning `name`). Querying before the
    /// first analyze answers an empty set. Names resolve against the
    /// engine's intern table at this boundary; the rows borrow, never
    /// clone.
    #[must_use]
    pub fn query_symbols(&self, name: &str) -> SymbolAnswer<'_> {
        query::symbols(&self.state, name)
    }

    /// The fuzzy discovery face: the workspace's declarations whose names
    /// fuzzy-match `query`, best-first (the dartq-index `fuzzy` module's
    /// ranking spec — exact prefix, then word-boundary camelCase, then
    /// contiguous substring, then sparse subsequence; ties by name length,
    /// then name bytes), capped at that module's result cap. References
    /// are not joined: discovery names symbols, the exact faces resolve
    /// their uses.
    ///
    /// Read-after-write contract: [`Self::query_symbols`]'s, verbatim — a
    /// pure read of the latest analyze's state that interns nothing (the
    /// exact lookup's one side effect does not exist here; the query folds
    /// to a scratch buffer). Querying before the first analyze answers an
    /// empty set.
    #[must_use]
    pub fn query_symbols_fuzzy(&self, query: &str) -> SymbolAnswer<'_> {
        query::symbols_fuzzy(&self.state, query)
    }

    /// The `query callers` face: every declaration whose body invokes
    /// `name` — the caller→callee walk over the maintained index state,
    /// each invocation site projected to its enclosing declaration (the
    /// rust-analyzer call-hierarchy two-step: use rows first, enclosing
    /// declaration second). One row per caller symbol however many of its
    /// sites invoke the name; rows borrow the engine's interned spellings.
    ///
    /// [`query`]'s module docs and `query::callers` carry the freshness,
    /// answer-domain, and cost contracts; like [`Self::query_symbols`] it
    /// is a pure read of the latest analyze's state, its only side effect
    /// interning `name`.
    #[must_use]
    pub fn query_callers(&self, name: &str) -> Vec<DeclHit<'_>> {
        query::callers(&self.state, name)
    }

    /// The override-family face: every container that declares `name`
    /// connected to the container at `file` through the inheritance
    /// closure, computed as a fixpoint over both directions (each joined
    /// member contributes its own declaring supertypes and subtypes, so
    /// second branches join too) — the whole hierarchy a member rename
    /// edits, an equivalence class whatever member the anchor names. The
    /// member anchor is the `(file, container spelling, lookup name)`
    /// triple the cursor faces resolve (a declaration hit's container or a
    /// use hit's target container); `query::override_family` carries the
    /// freshness, answer-domain, and cost contracts. Like
    /// [`Self::query_symbols`] it is a pure read of the latest analyze's
    /// state, its only side effect interning the two spellings; the
    /// answer's container spellings borrow, never clone.
    #[must_use]
    pub fn override_family<'a>(
        &'a self,
        file: FileId,
        container: &str,
        name: &str,
    ) -> Vec<(FileId, &'a str)> {
        let container = self.state.strings.intern(container);
        let name = self.state.strings.intern(name);
        query::override_family(&self.state, (file, container), name)
    }

    /// The position-resolution face: what the maintained index rows hold
    /// under `offset` (UTF-16 code units, the engine's external
    /// convention) in `file` — the shared substrate the
    /// cursor-interactive faces (goto-def, hover, rename, completion
    /// context) resolve through. [`query`]'s module docs and
    /// `query::resolve_at` carry the freshness, answer-domain, and cost
    /// contracts; like [`Self::query_symbols`] it is a pure read of the
    /// latest analyze's state, with no side effects at all.
    #[must_use]
    pub fn resolve_at(&self, file: FileId, offset: u32) -> Option<PositionAnswer<'_>> {
        query::resolve_at(&self.state, file, offset)
    }

    /// The built-in completion face: the candidates the maintained index
    /// proves visible at `offset` (UTF-16 code units, the engine's
    /// external convention) in `file`, prefix-filtered by the identifier
    /// fragment immediately before the cursor. There is no plugin escape —
    /// the plugin protocol rejects a `completions` capability by
    /// construction — so this face is the whole completion story, and its
    /// candidate domain is the resolution graph at M1 fidelity: the file's
    /// own library-scope declarations, the distinct target names of its
    /// own resolved references, and the import prefixes it arms. Members,
    /// locals, and other names-table residents offer no candidate (the
    /// same boundary [`Engine::resolve_at`] documents); a member-access
    /// cursor answers the empty set.
    ///
    /// [`query`]'s module docs and `query::complete_at` carry the
    /// freshness, answer-domain, word-extraction, and cost contracts;
    /// like [`Self::resolve_at`] it is a pure read of the latest
    /// analyze's state — the word extraction reads the analyzed
    /// snapshot's own text — with no side effects at all.
    #[must_use]
    pub fn complete_at(&self, file: FileId, offset: u32) -> Option<CompletionAnswer<'_>> {
        query::complete_at(&self.state, file, offset)
    }

    /// discovery face: every package root (from the identity table),
    /// walked whole — each root-level `*.dart` file and every non-dot,
    /// non-excluded subdirectory, the oracle's included-folder walk
    /// (`context_root.dart` `_includedFilesInFolder`). A bare no-pubspec
    /// context carries no package identity, so its single root is the
    /// analyzed directory itself (`state::context_roots`) — the oracle's
    /// `BasicWorkspace` context root, walked whole. A nested package root
    /// is walked by its own pass, never by its parent's, so each file is
    /// discovered once under its own package. The only built-in exclusion is the
    /// oracle's dot rule, checked on every child path — directories and
    /// files alike (context_root.dart:146-166 `_isExcluded`; the same rule
    /// the CLI walk ships). `build`/`node_modules` are `analysis_options`
    /// concerns (excluded globs), not walk-level ones: the official server
    /// reports *unexcluded* `node_modules` dirs as a performance warning
    /// and advises adding them to the options exclude list
    /// (performance_page.dart:272-354), so they are demonstrably not
    /// excluded by default. The dot rule is not options-overridable — the
    /// oracle checks it before the globs; options excludes compose on top.
    /// Symlink rule, both halves: a symlinked `.dart` file is included when
    /// its target stats as a regular file (dangling links are skipped — the
    /// oracle analyzes linked files too, so skipping them would flood the
    /// differential gate with phantom oracle-only entries), while a
    /// symlinked directory is never descended into (cycle safety). Interns
    /// paths, enqueues the bytes as a `set_content` batch, and reports the
    /// file/LOC counts the metrics hook needs (one pass; LOC counts lines).
    ///
    /// # Errors
    ///
    /// Propagates I/O errors from reading discovered files.
    pub fn discover_workspace(&mut self) -> std::io::Result<DiscoveryStats> {
        let roots = state::context_roots(&self.state.packages, &self.state.nested_roots);

        let mut stats = DiscoveryStats::default();
        // Every package root, so a parent's walk stops at a nested root:
        // the nested package's files belong to the nested walk (each file
        // is discovered exactly once, attributed to its own package).
        let all_roots: FxHashSet<PathBuf> = roots.iter().cloned().collect();
        // Phase 1 — every root's walk fans out at once (each is pure,
        // independent directory I/O). The per-root walks used to run one
        // after another, each closing on its own sort and read barrier: on
        // a many-package workspace (the 10⁵-file corpus carries 402 roots)
        // that serialized hundreds of short phases whose read batches held
        // only a handful of parallel slices. The roots' accepted lists come
        // back in the sorted root order, each list sorted — exactly the
        // order the serial per-root loop enqueued in.
        let options = &self.state.options;
        let accepted: Vec<Vec<PathBuf>> = roots
            .par_iter()
            .map(|root| discover_root(options, root, &all_roots))
            .collect();
        let accepted: Vec<PathBuf> = accepted.into_iter().flatten().collect();
        // Phase 2 — one global load over the whole ordered list: small
        // files owned, large ones mapped (`open_source`), LOC counted, and
        // the path normalization (one `realpath` per distinct parent per
        // 32-path slice, `normalize_paths`) riding the same jobs, so the
        // serial id pass below mints ids syscall-free. The loads run in
        // chunks of `DISCOVERY_LOAD_CHUNK`, each chunk enqueued before the
        // next loads: the bound caps the in-flight result vector, while the
        // texts themselves are retained by the pending overlay until apply
        // whatever the chunking (the mapping store then shares the leases
        // into the CAS table by refcount at apply — the text never copies
        // off the page cache; an owned store copies once at apply's
        // `put_text`). Per file the intern/enqueue path and the stats are
        // identical to the per-root form.
        for chunk in accepted.chunks(DISCOVERY_LOAD_CHUNK) {
            let reads: Vec<(PathBuf, Result<(SourceText, u64), OpenError>)> = chunk
                .par_chunks(32)
                .flat_map_iter(|slice| {
                    let refs: Vec<&Path> = slice.iter().map(PathBuf::as_path).collect();
                    let normalized = dartq_source::normalize_paths(&refs);
                    slice.iter().zip(normalized).map(|(path, normalized)| {
                        let read = dartq_source::open_source(path).map(|text| {
                            let loc = u64::from(
                                u32::try_from(memchr::memchr_iter(b'\n', text.as_bytes()).count())
                                    .unwrap_or(u32::MAX),
                            );
                            (text, loc)
                        });
                        (normalized, read)
                    })
                })
                .collect();
            // Enqueue in the sorted order the loads were issued in. The
            // pending overlay is last-wins per path, so content would land
            // identically in any order, but a fixed enqueue order keeps the
            // differential harness byte-stable. A load failure surfaces at
            // its sorted position with everything before it already
            // enqueued — the surfaced error is the first in sorted order.
            // The span-capacity rejections are not failures: the file is
            // recorded for the notice face and skipped, and the walk
            // continues (an over-capacity file must cost a notice, not the
            // run).
            for (path, (normalized, read)) in chunk.iter().zip(reads) {
                match read {
                    Ok((text, loc)) => {
                        stats.loc_total += loc;
                        stats.file_count += 1;
                        self.set_source_normalized(path, normalized.clone(), text);
                        // The refresh guard's stamp (#2596): recorded
                        // here so the first refresh after discovery is a
                        // pure stat pass.
                        self.source_stamps.insert(normalized, stamp(path));
                    }
                    Err(OpenError::TooLarge { .. }) => stats.oversized.push(path.clone()),
                    // A file that is not UTF-8 is no source, as the
                    // analyzer cannot read it; stamped, so a refresh reads
                    // it again only once it changes.
                    Err(OpenError::Undecodable) => {
                        self.source_stamps.insert(normalized, stamp(path));
                    }
                    Err(OpenError::Io(error)) => return Err(error),
                }
            }
        }
        Ok(stats)
    }

    /// The stat-guarded workspace refresh (#2596): re-walks the discovery
    /// roots and picks up what moved on disk since the last load — a
    /// changed file re-reads, a new file loads, a vanished file removes.
    /// Sources whose (mtime, size) stamp is unchanged are not touched, so
    /// a quiet tree pays one parallel directory walk plus one stat per
    /// file and zero reads (the pubspec guard's posture, widened to the
    /// source set; the lazy-boot resident lost its accidental freshness
    /// surface when the eager per-connection sweep retired, and this is
    /// its deliberate replacement — called from the daemon's drain seam
    /// ahead of every engine-work turn, so an out-of-band edit is visible
    /// to the next analyze).
    ///
    /// The reload stages through the pending overlay exactly like
    /// discovery, so an overlay change staged by the same turn for the
    /// same path still wins (last write in the pending map), and an
    /// unchanged re-read is content-deduped at apply.
    ///
    /// The universe roots themselves stay as assembled: a pub get that
    /// adds a package changes the resolution table, not this walk — the
    /// daemon refreshes its advisory face on config-input moves, and
    /// mid-session re-assembly remains out of scope.
    ///
    /// New files admit under the session's live-path ceiling
    /// (`live_path_cap`, the sync-batch gate's governance held over the
    /// walk): once loading the next unseen path would push the interned
    /// count past the cap, that path — and every further new one — is
    /// skipped this pass and counted in [`RefreshStats::skipped`], retried
    /// by the next pass (removals this pass free room for it). Already
    /// loaded paths reload freely: a re-read replaces content, it never
    /// grows residency.
    ///
    /// # Errors
    ///
    /// [`std::io::Error`] propagated from the root walk's listing (the
    /// same surface [`Engine::discover_workspace`] fails on); per-file
    /// read and stat failures skip the file (the next pass retries — a
    /// transient race is never a failed refresh).
    pub fn refresh_workspace(&mut self, live_path_cap: usize) -> std::io::Result<RefreshStats> {
        let roots = state::context_roots(&self.state.packages, &self.state.nested_roots);
        let all_roots: FxHashSet<PathBuf> = roots.iter().cloned().collect();
        let options = &self.state.options;
        let accepted: Vec<Vec<PathBuf>> = roots
            .par_iter()
            .map(|root| discover_root(options, root, &all_roots))
            .collect();
        let accepted: Vec<PathBuf> = accepted.into_iter().flatten().collect();

        let mut stats = RefreshStats::default();
        let mut live = self.file_table().len();
        let mut walked: FxHashSet<PathBuf> = FxHashSet::default();
        for chunk in accepted.chunks(DISCOVERY_LOAD_CHUNK) {
            let refs: Vec<&Path> = chunk.iter().map(PathBuf::as_path).collect();
            let normalized = dartq_source::normalize_paths(&refs);
            for (path, normalized) in chunk.iter().zip(normalized) {
                walked.insert(normalized.clone());
                let stamp = stamp(path);
                let known = self.source_stamps.contains_key(&normalized);
                if known && self.source_stamps.get(&normalized) == Some(&stamp) {
                    continue; // unchanged on disk since the last load
                }
                if !known && live >= live_path_cap {
                    // A new path past the session's live-path ceiling:
                    // skipped this pass, retried by the next (the
                    // sync-batch gate's residency governance).
                    stats.skipped += 1;
                    continue;
                }
                match dartq_source::open_source(path) {
                    Ok(text) => {
                        self.set_source_normalized(path, normalized.clone(), text);
                        stats.reloaded += 1;
                        if !known {
                            live += 1;
                        }
                    }
                    // No longer UTF-8: the source leaves, the stamp stays.
                    Err(dartq_source::OpenError::Undecodable) => {
                        if known && self.remove_file(&normalized).is_ok() {
                            stats.removed += 1;
                        }
                    }
                    // Too-large or unreadable now: drop the stamp so the
                    // next pass retries the load.
                    Err(_) => {
                        self.source_stamps.remove(&normalized);
                        continue;
                    }
                }
                self.source_stamps.insert(normalized, stamp);
            }
        }
        // Removals: every previously stamped path the walk no longer
        // reaches leaves the workspace — stage the removal and forget the
        // stamp. A path the engine never interned cannot remove; stamped
        // implies loaded implies interned, so the miss is defensive only.
        let vanished: Vec<PathBuf> = self
            .source_stamps
            .keys()
            .filter(|path| !walked.contains(*path))
            .cloned()
            .collect();
        for path in vanished {
            self.source_stamps.remove(&path);
            if self.remove_file(&path).is_ok() {
                stats.removed += 1;
            }
        }
        Ok(stats)
    }

    /// The workspace's freshness stamp set (#4243): the stat-only walk
    /// over every input the rendered answer reads — every discovered
    /// `.dart` file (the `discover_root` predicate, no bytes read),
    /// every options entry's located file (the nested-options gap the
    /// context salt leaves), every package-table pubspec, and the
    /// consumed `package_config.json` — each stamped with the full
    /// identity tuple ([`state::persist::AnswerStamp`]). Sorted by
    /// normalized path, deduped; a file that cannot stat is omitted, so
    /// its later appearance changes the set. The probe compares this set
    /// against the record's read-time capture; set equality plus the
    /// envelope key's dimensions is the warm-serve trust boundary.
    ///
    /// The caller runs this BEFORE the turn's reads (discovery, options
    /// loads): an edit racing the run leaves the captured stamps older
    /// than the tree, which over-invalidates on the next probe — the
    /// safe direction by construction.
    #[must_use]
    pub fn stat_workspace(&self) -> Vec<(PathBuf, state::persist::AnswerStamp)> {
        workspace_stamps(
            &self.state.packages,
            &self.state.options,
            &self.context_root,
            &self.state.nested_roots,
        )
    }
}

/// The generation header over an analysis context's identity inputs —
/// the one derivation [`Engine::snapshot_header`] and the pre-assembly
/// probe ([`probe_answer_unassembled`]) share, so an engine-backed key
/// and an unassembled key can never spell differently.
fn generation_header(
    sdk: &SdkSnapshot,
    target: &str,
    packages: &PackageTable,
    context_root: &Path,
    declared_variables: &rustc_hash::FxHashMap<String, String>,
) -> GenerationHeader {
    let mut roots: Vec<PathBuf> = packages
        .iter()
        .map(|package| package.root.clone())
        .collect();
    roots.sort();
    roots.dedup();
    GenerationHeader {
        format_version: SNAPSHOT_FORMAT_VERSION,
        semantic_version: state::FACTS_SEMANTIC_VERSION,
        sdk_identity: state::persist::sdk_identity(sdk, target),
        package_graph_fingerprint: state::persist::package_graph_fingerprint(packages),
        context_salt: state::persist::context_salt(
            state::persist::analyzer_build(),
            context_root,
            target,
            declared_variables,
            &roots,
        ),
    }
}

/// The workspace's freshness stamp set ([`Engine::stat_workspace`]'s
/// derivation, shared with the pre-assembly probe): the stat-only walk
/// over the context roots' discovered `.dart` universe, every options
/// entry's located file, every package-table pubspec, and the consumed
/// `package_config.json` — derived from the same context inputs
/// [`state::EngineState::new`] assembles, never a second spelling.
fn workspace_stamps(
    packages: &PackageTable,
    options: &rustc_hash::FxHashMap<PathBuf, std::sync::Arc<analysis_options::AnalysisOptions>>,
    context_root: &Path,
    nested_roots: &[PathBuf],
) -> Vec<(PathBuf, state::persist::AnswerStamp)> {
    // The discovered `.dart` universe: exactly the walk discovery
    // enqueues, stat-only.
    let roots = state::context_roots(packages, nested_roots);
    let all_roots: FxHashSet<PathBuf> = roots.iter().cloned().collect();
    let mut paths: Vec<PathBuf> = roots
        .par_iter()
        .map(|root| discover_root(options, root, &all_roots))
        .collect::<Vec<_>>()
        .into_iter()
        .flatten()
        .collect();
    // Every options entry's located file — the root entries resolve
    // through the ancestor walk, nested entries are their own files;
    // the dedup below folds the shared ancestors.
    let mut option_files: Vec<PathBuf> = options
        .keys()
        .filter_map(|dir| analysis_options::AnalysisOptions::find_for_dir(dir))
        .collect();
    option_files.sort();
    option_files.dedup();
    paths.extend(option_files);
    // Every package-table pubspec (the raw-bytes face the pubspec
    // lint reads; the package-graph fingerprint pins identity
    // columns, never content) and the consumed package config.
    paths.extend(
        packages
            .iter()
            .map(|package| package.root.join("pubspec.yaml")),
    );
    paths.push(context_root.join("package_config.json"));
    // One normalization pass (the discovery spelling — symlinked
    // parents canonicalize so two processes derive one set), then the
    // parallel stat fan-out.
    let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let normalized = dartq_source::normalize_paths(&refs);
    let mut stamps: Vec<(PathBuf, state::persist::AnswerStamp)> = paths
        .par_iter()
        .zip(&normalized)
        .filter_map(|(path, normalized)| {
            state::persist::AnswerStamp::capture(path).map(|stamp| (normalized.clone(), stamp))
        })
        .collect();
    stamps.sort_by(|a, b| {
        a.0.as_os_str()
            .as_encoded_bytes()
            .cmp(b.0.as_os_str().as_encoded_bytes())
    });
    stamps.dedup_by(|a, b| a.0 == b.0);
    stamps
}

/// The answered-turn record read at `root` under `key` — the probe core
/// [`Engine::probe_answer`] and [`probe_answer_unassembled`] share: the
/// sidecar read, the read-time stamp comparison, and the blob read, all
/// straight from the store's on-disk layout (no books needed — the
/// record's blob is content-addressed and eviction removes the file, so
/// a present file is the whole truth). Any leg's failure is a miss.
fn probe_answer_at(
    root: &Path,
    key: &[u8; 16],
    stamps: &[(PathBuf, state::persist::AnswerStamp)],
) -> state::persist::AnswerProbe {
    let path = store::answer_record_path(root, key);
    let Some(sidecar) = store::read_answer_record(&path).ok() else {
        return state::persist::AnswerProbe::Miss(state::persist::AnswerMiss::NoRecord);
    };
    // The miss-path unlink (#4273): a sidecar read past this point is dead
    // once judged — decode, stamp, and blob misses can never hit again
    // without a re-persist — so each miss unlinks it under the
    // concurrent-writer guard (a re-persist that landed fresh bytes
    // between the read and the unlink is spared; hits pay nothing — the
    // warm path's zero-extra-syscall contract).
    let unlink_dead = |reason: state::persist::AnswerMiss| {
        store::remove_answer_record_if(&path, &sidecar);
        state::persist::AnswerProbe::Miss(reason)
    };
    let Some(record) = state::persist::decode_answer(&sidecar) else {
        return unlink_dead(state::persist::AnswerMiss::Decode);
    };
    if record.stamps.as_slice() != stamps {
        return unlink_dead(state::persist::AnswerMiss::Stamps);
    }
    let Some(blob) = dartq_source::ContentId::parse_hex(&record.blob).ok() else {
        return unlink_dead(state::persist::AnswerMiss::Decode);
    };
    let Some(bytes) = std::fs::read(store::answer_blob_path(root, &blob)).ok() else {
        return unlink_dead(state::persist::AnswerMiss::Blob);
    };
    state::persist::AnswerProbe::Hit {
        bytes,
        summary: record.summary,
    }
}

/// The one-shot face's pre-assembly answered-turn probe (#4260): derives
/// the probe's every input — the generation header, the feature-grants
/// fingerprint, and the workspace stamps — straight from an assembled
/// [`EngineConfig`], through the same derivations the assembled engine
/// folds (`generation_header`, `state::EngineState::new`'s options
/// and grants, `workspace_stamps`), and probes the record store under
/// `cache_root` without opening any store (the sidecar and blob read by
/// path) and without constructing an engine. A hit lets the caller serve
/// the recorded stdout before `Engine::new` and the store arms ever run;
/// a miss hands back the read-time stamps for the persist side, the same
/// capture an assembled [`Engine::stat_workspace`] would produce.
///
/// `cache_root` is the content store's root ([`store::default_root`]'s
/// spelling); the store need not exist — every read failure is a miss,
/// never an error (the pure-accelerator contract).
#[must_use]
pub fn probe_answer_unassembled(
    config: &EngineConfig,
    cache_root: &Path,
    shape: &state::persist::AnswerShape,
) -> (
    state::persist::AnswerProbe,
    Vec<(PathBuf, state::persist::AnswerStamp)>,
) {
    // The header's one heavy input is the analyzer build (the current
    // executable's content hash); the options, grants, and stamps legs
    // are independent of it, so the header derives beside them — the
    // two legs' costs overlap instead of adding.
    let (header, grants, stamps) = std::thread::scope(|scope| {
        let header = scope.spawn(|| {
            generation_header(
                &config.sdk,
                &config.target,
                &config.packages,
                &config.config_dir,
                &config.declared_variables,
            )
        });
        let options = analysis_options::AnalysisOptions::for_roots(
            &state::context_roots(&config.packages, &config.context_roots),
            &config.pub_config,
            &config.config_dir,
        );
        let grants = state::FeatureGrants::new(
            &config.sdk,
            &config.target,
            &config.packages,
            &options,
            &config.experiments,
        )
        .fingerprint();
        let stamps = workspace_stamps(
            &config.packages,
            &options,
            &config.config_dir,
            &config.context_roots,
        );
        (
            header.join().expect("the header derivation cannot panic"),
            grants,
            stamps,
        )
    });
    let key = state::persist::envelope_key(&header, grants, shape);
    (probe_answer_at(cache_root, &key, &stamps), stamps)
}

/// One refresh pass's outcome (#2596): how many sources re-read from
/// disk, how many removed, and how many new paths the live-path ceiling
/// refused this pass, everything else having matched its stamp.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefreshStats {
    /// Sources whose stamp moved (or that were new) and re-read.
    pub reloaded: usize,
    /// Previously loaded sources the walk no longer reaches.
    pub removed: usize,
    /// New paths skipped past the live-path ceiling (retried next pass).
    pub skipped: usize,
}

/// A file's disk stamp: the modification time and size, `None` on a
/// filesystem that reports no mtime (the caller re-reads every pass).
fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// One package root's accepted `.dart` files, sorted: the root's own files
/// plus the parallel walk of every non-dot, non-excluded child directory
/// that is not itself a package root. Reads only the options map, so the
/// roots fan out without sharing the engine across workers.
fn discover_root(
    options: &FxHashMap<PathBuf, Arc<analysis_options::AnalysisOptions>>,
    root: &Path,
    all_roots: &FxHashSet<PathBuf>,
) -> Vec<PathBuf> {
    {
        {
            // The governing options: the root's entry plus every
            // nested options directory under it. Excluded paths leave the
            // analysis set — directories are not descended into, files are
            // not interned — so neither diagnostics nor lints ever see
            // them. The predicate unions each governing entry's globs,
            // anchored to their declaring directories (the official
            // `root.excludedGlobs` accumulation, context_locator.dart
            // :402-409), so a nested file's excludes prune only its subtree.
            let governing: Vec<(PathBuf, Arc<analysis_options::AnalysisOptions>)> = options
                .iter()
                .filter(|(key, _)| key.starts_with(root))
                .map(|(key, options)| (key.clone(), Arc::clone(options)))
                .collect();
            let is_excluded = |path: &Path| {
                governing
                    .iter()
                    .any(|(key, options)| path.starts_with(key) && options.is_excluded(path))
            };
            // The whole root, like the oracle's included-folder walk
            // (context_root.dart `_includedFilesInFolder`: every child folder
            // not excluded by the dot rule or the options globs) — not only
            // the conventional `lib`/`bin`/`test`/`tool` surfaces: a `tests/`
            // or `example/` directory is analyzed too. Directly-in-root dart
            // files are collected below, never queued (the walk's `read_dir`
            // on a file is ENOTDIR and would silently drop them).
            let mut queue: Vec<PathBuf> = std::fs::read_dir(root)
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
                        .filter(|entry| !entry.file_name().as_encoded_bytes().starts_with(b"."))
                        .map(|entry| entry.path())
                        .filter(|path| !all_roots.contains(path) && !is_excluded(path))
                        .collect()
                })
                .unwrap_or_default();
            // Accepts one `.dart` file — the shared tail of the root pass
            // and the walk below. Reading and enqueueing happen after the
            // walk, parallelized over the sorted path list.
            let mut accepted: Vec<PathBuf> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(root) {
                for entry in entries.flatten() {
                    let Ok(file_type) = entry.file_type() else {
                        continue;
                    };
                    let path = entry.path();
                    // The dot rule covers files too: the oracle's
                    // `_isExcluded` checks the basename of the path itself
                    // before its parent components.
                    if entry.file_name().as_encoded_bytes().starts_with(b".") {
                        continue;
                    }
                    if path.extension().is_some_and(|ext| ext == "dart")
                        && (file_type.is_file()
                            || (file_type.is_symlink()
                                && std::fs::metadata(&path).is_ok_and(|meta| meta.is_file())))
                        && !is_excluded(&path)
                    {
                        accepted.push(path);
                    }
                }
            }
            // The walk fans out per directory over rayon (each subtree's
            // `read_dir` is independent I/O); the per-entry predicate is the
            // serial walk's verbatim, and the sort below pins the order.
            fn walk(
                dir: &Path,
                is_excluded: &(dyn Fn(&Path) -> bool + Sync),
                all_roots: &FxHashSet<PathBuf>,
            ) -> Vec<PathBuf> {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    return Vec::new();
                };
                let mut files = Vec::new();
                let mut subdirs = Vec::new();
                for entry in entries.flatten() {
                    let Ok(file_type) = entry.file_type() else {
                        continue;
                    };
                    let path = entry.path();
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if file_type.is_dir() {
                        if name.starts_with('.') || is_excluded(&path) || all_roots.contains(&path)
                        {
                            continue;
                        }
                        subdirs.push(path);
                    } else if path.extension().is_some_and(|ext| ext == "dart")
                        // The dot rule covers files too: the oracle's
                        // `_isExcluded` rejects `.hidden.dart` like any dot
                        // path.
                        && !name.starts_with('.')
                        // `entry.file_type()` reports link-host facts (it does
                        // not follow symlinks): a symlinked `.dart` file is
                        // neither `is_dir` nor `is_file` there, yet the
                        // oracle analyzes it — stat the target
                        // (`fs::metadata` follows the link) and accept
                        // regular files; a dangling link has no target and
                        // is skipped. Symlinked directories are still never
                        // descended (the `is_dir` arm never queues them).
                        && (file_type.is_file()
                            || (file_type.is_symlink()
                                && std::fs::metadata(&path)
                                    .is_ok_and(|meta| meta.is_file())))
                        && !is_excluded(&path)
                    {
                        files.push(path);
                    }
                }
                files.extend(
                    subdirs
                        .par_iter()
                        .flat_map_iter(|sub| walk(sub, is_excluded, all_roots))
                        .collect::<Vec<_>>(),
                );
                files
            }
            accepted.extend(
                std::mem::take(&mut queue)
                    .par_iter()
                    .flat_map_iter(|dir| walk(dir, &is_excluded, all_roots))
                    .collect::<Vec<_>>(),
            );
            // `read_dir` yields entries in platform-dependent order, so the
            // serial walk's enqueue order was never stable run-to-run;
            // sorting pins discovery to one deterministic path order.
            accepted.par_sort_unstable();
            accepted
        }
    }
}

impl Engine {
    /// The engine's file table (the CLI's `FileLayoutProvider` backing).
    #[must_use]
    pub fn file_table(&self) -> &FileTable {
        &self.state.files
    }

    /// The context's package identity table — the lint face's package
    /// attribution (`PackageTable::containing`) and its workspace member
    /// set ([`PackageTable::workspace_members`]).
    #[must_use]
    pub fn packages(&self) -> &dartq_package::PackageTable {
        &self.state.packages
    }

    /// The merged analysis options governing `root` (a package root), or
    /// `None` when the root has no options file in its ancestry. The lint
    /// face resolves its enable set from [`analysis_options::AnalysisOptions::lint_rules`];
    /// discovery has already applied [`analysis_options::AnalysisOptions::is_excluded`]
    /// over every governing entry (the root's plus the nested options
    /// directories inside it).
    #[must_use]
    pub fn options_for_root(&self, root: &Path) -> Option<&analysis_options::AnalysisOptions> {
        self.state.options.get(root).map(Arc::as_ref)
    }

    /// The loaded options entries keyed at their governing directory — the
    /// context roots' own entries plus every nested options directory
    /// inside them ([`analysis_options::AnalysisOptions::for_roots`], the
    /// same map `Engine::option_issue_rows` joins through). The CLI's
    /// inner-options face walks it; the map is a hash, so callers order
    /// for themselves.
    pub fn options_entries(
        &self,
    ) -> impl Iterator<Item = (&Path, &analysis_options::AnalysisOptions)> {
        self.state
            .options
            .iter()
            .map(|(dir, options)| (dir.as_path(), Arc::as_ref(options)))
    }

    /// The line index of a resident file. Options-file rows resolve through
    /// the options face: their file is never resident as Dart, and the
    /// captured load-time index is the positions source
    /// ([`analysis_options::AnalysisOptions`] layout).
    #[must_use]
    pub fn line_index(&self, file: FileId) -> Option<&LineIndex> {
        if let Some(facts) = self.state.residency.get(&file) {
            return Some(&facts.line_index);
        }
        // A dependency unit's face: a context message anchors there (an
        // overridden member declared in a pub-cache file) and the output
        // writers resolve its line the same way.
        if let Some(unit) = self.state.deps.units.get(&file) {
            return Some(&unit.facts.line_index);
        }
        if let Some((_, index)) = self.state.reported.get(&file) {
            return Some(index);
        }
        let path = self.state.files.path(file)?;
        self.state
            .options
            .values()
            .find(|options| options.file_path == path)
            .and_then(|options| options.layout.as_ref())
            .map(|(_, index)| index)
    }

    /// The resident bytes of a file. Reported non-Dart files (the pubspec
    /// face) and options-file rows resolve through their captured layouts
    /// (see [`Engine::line_index`]). A dependency unit retains no store
    /// bytes (#4217): its source is read back from disk on first demand
    /// and memoized on the unit itself, so the query faces (rename's
    /// spelling check, position conversion) see the same text the unit
    /// was computed from.
    #[must_use]
    pub fn content(&self, file: FileId) -> Option<&[u8]> {
        if let Some(facts) = self.state.residency.get(&file) {
            return self.state.store.get(facts.content);
        }
        if let Some(unit) = self.state.deps.units.get(&file) {
            return unit.source_bytes(self.state.files.path(file));
        }
        if let Some((text, _)) = self.state.reported.get(&file) {
            return Some(text.as_bytes());
        }
        let path = self.state.files.path(file)?;
        self.state
            .options
            .values()
            .find(|options| options.file_path == path)
            .and_then(|options| options.layout.as_ref())
            .map(|(text, _)| text.as_bytes())
    }

    /// The resident facts of one file — the baked API signature, the
    /// element model, the directives, the syntax + URI-layer diagnostics,
    /// the line index — or `None` when the file is not resident. The read
    /// face batch queries assemble over (#341's accessor face): a query
    /// reads what analysis already computed instead of re-deriving it.
    #[must_use]
    pub fn file_facts(&self, file: FileId) -> Option<&state::UnitFacts> {
        self.state.residency.get(&file).map(Arc::as_ref)
    }

    /// The maintained capture of a resident file — the declaration surface
    /// plus raw reference sites analyze recaptures per changed file
    /// — or `None` before the file's first analyze
    /// covers it. The raw-row read face the index-backed queries assemble
    /// over: [`Engine::query_symbols`]'s substrate at row fidelity, the
    /// rows' `StringId`s native to [`Engine::strings`].
    #[must_use]
    pub fn file_capture(&self, file: FileId) -> Option<&FileCapture> {
        self.state.capture(file).map(Arc::as_ref)
    }

    /// How many resident files' raw reference sites are mounted in the
    /// site cache — the occupancy hook of the `#1859` LRU (capped
    /// oldest-first; shed files' captures keep their declaration surface
    /// and re-derive sites on the next library build). The
    /// memory-accounting face reads it beside the per-structure byte
    /// getters.
    #[must_use]
    pub fn sites_occupancy(&self) -> usize {
        self.state.sites_occupancy()
    }

    /// Every live library's maintained reference surface, ascending by
    /// library id — rebuilt whole at each `LibraryAnalyzed` point and
    /// dropped with the library at retirement, the fresh partition
    /// [`Engine::query_symbols`] reads.
    pub fn library_surfaces(&self) -> impl Iterator<Item = (LibraryId, &LibraryIndex)> + '_ {
        self.state.surfaces()
    }

    /// The per-declaration reachability map (#1199) — the engine-level
    /// pass the `unreachable_from_main` lint shell mounts on
    /// ([`reachability`] for the entry, edge, and attribution contract).
    /// Lazy and memoized (#1383): the analyze only arms the rebuild, the
    /// first read after it pays the build (salvaged per unit — only the
    /// units whose inputs moved re-derive), and every further read clones
    /// the standing map, so the read-after-write posture stays
    /// [`Engine::query_symbols`]'s: the map reflects the latest completed
    /// analyze. A read that lands after an apply no analyze has absorbed
    /// serves the standing map instead of building over in-flight
    /// residency. `None` before the first analyze. Never panics: a poisoned
    /// memo mutex recovers its guard (the crate's
    /// `unwrap_or_else(PoisonError::into_inner)` policy), and a build over
    /// state whose pairing contracts broke degrades to the salvaged
    /// partial map instead of crashing the read.
    #[must_use]
    pub fn reachability(&self) -> Option<Arc<Reachability>> {
        let mut memo = self
            .state
            .reachability
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !memo.armed || memo.applied {
            // Never armed (no analyze completed), or an apply is in flight:
            // serve whatever the last completed analyze left behind — for a
            // cold engine that is `None`, for a warm one the standing map.
            return memo.map.clone();
        }
        if memo.stale || memo.map.is_none() {
            let prev = memo.map.take();
            // The lazy read's token never fires — the read's contract is
            // to answer, not to yield; the warm lane's token is the live
            // one the caller's cancel source flips.
            let token = CancellationToken::new();
            // Unreachable under a fresh token; the memo keeps its
            // stale flag and standing map — the read serves what it
            // had rather than failing.
            if let Ok(map) = crate::reachability::build(&self.state, prev, &token) {
                memo.map = Some(map);
                memo.stale = false;
            }
        }
        memo.map.clone()
    }

    /// Whether the `Tier::Background` warm lane is armed — the O(1)
    /// readiness probe the scheduler-side caller checks before queueing a
    /// warm task. An analyze's settle arms the lane (see
    /// [`Engine::warm_step`]); the flag is optimistic in that a settle
    /// with nothing to warm still arms, and the first step disarms it.
    #[must_use]
    pub fn warm_pending(&self) -> bool {
        self.state.warm_pending()
    }

    /// One bounded warm chunk — the `Tier::Background` producer
    /// (rust-analyzer's `parallel_prime_caches` posture, `warm` module
    /// docs for the targets and mechanics). Runs the plan's next slice:
    /// the reachability build if the memo needs one, else up to
    /// `WARM_STEP_FILES` scanned-face fills. `cancel` is the same
    /// cooperative token the analyze checkpoints ride — a flip stops the
    /// step mid-plan with the remainder still armed.
    ///
    /// Output-neutral by construction: every item the lane fills is a
    /// pure function of the settled state — the same `Arc` a lazy read or
    /// a cache-miss fallback would produce — so warming can only move
    /// work off the critical path, never change an answer.
    pub fn warm_step(&mut self, cancel: &CancellationToken) -> WarmStep {
        self.state.warm_step(cancel)
    }

    /// The cumulative warm counters: items produced (a cached scanned
    /// face, the reachability map) and items visited without work (left
    /// residency, already warm, budget-paused) — the observability face
    /// beside [`Engine::sites_occupancy`] and the memory-report counters.
    #[must_use]
    pub fn warm_stats(&self) -> WarmStats {
        self.state.warm_stats()
    }

    /// The memory posture over the armed budget ladder: the limit, how far
    /// it descended, the deepest tier's machine key, and the ladder's last
    /// phase-boundary RSS sample — the data `dartq/memory` (daemon) and
    /// `--memory-report` (CLI) surface. Read-only: nothing here samples;
    /// the readings are the boundary polls'. An unbudgeted engine answers
    /// the default — the sampler never runs, so the face reports nothing
    /// armed, nothing sampled, nothing degraded.
    #[must_use]
    pub fn memory_status(&self) -> MemoryStatus {
        self.state.memory_status()
    }

    /// The engine's intern table — the one table every resident fact's
    /// `StringId`s resolve against. Mutex-guarded interning makes sharing
    /// it the contract: a query reading resident facts resolves (and, on
    /// its own additions, interns) here, exactly the documented
    /// `query_symbols` posture — the only side effect is interning.
    #[must_use]
    pub fn strings(&self) -> &StringTable {
        &self.state.strings
    }

    /// Distinct contents the store currently holds — the entry-count half of
    /// the store's observable memory budget. Under steady editing the count
    /// is bounded by residency + the facts-cache cap + the sweep threshold
    /// (amortized mark-sweep; the daemon memory law).
    #[must_use]
    pub fn stored_contents(&self) -> usize {
        self.state.store.len()
    }

    /// Total bytes the store currently holds — the byte-count half of the
    /// store's observable memory budget.
    #[must_use]
    pub fn stored_bytes(&self) -> u64 {
        self.state.store.len_bytes()
    }

    /// Bytes the store serves out of read-only file mappings — the
    /// evictable page-cache share of [`stored_bytes`](Self::stored_bytes).
    /// Heap-only stores answer `0`; the serial-phase PSS probe reads this
    /// to split resident-anonymous bytes from file-backed ones.
    #[must_use]
    pub fn stored_mapped_bytes(&self) -> u64 {
        self.state.store.mapped_bytes()
    }

    /// Exact byte footprint of the per-target adjacency indexes (reverse
    /// import edges, part-directive offers, import/export sources) — the S6
    /// graph-maps segment of the RSS decomposition probe. Exact under the
    /// row-level CSR layout: slot arena at reserved capacity plus each live
    /// row's boxed payload.
    #[must_use]
    pub fn graph_maps_bytes(&self) -> u64 {
        self.state.graph_maps_bytes()
    }

    /// The memory decomposition (#2210): `(family, bytes, kind)` rows over
    /// every resident family the engine holds, `kind` one of `exact`
    /// (owned columns at capacity), `est` (per-entry constant × count) or
    /// `count` (an entry count, not bytes). O(residency), read-only; the
    /// analyze face prints it only under the `DARTQ_RSS_DECOMPOSITION`
    /// probe, so a disarmed run never calls it.
    #[doc(hidden)]
    #[must_use]
    pub fn memory_report(&self) -> Vec<(&'static str, u64, &'static str)> {
        self.state.memory_report()
    }

    /// [`memory_report`](Self::memory_report) plus the families the
    /// residency face cannot see from inside `state.rs` — the dep-closure
    /// index ([`crate::deps::DepIndex`]), the interning tables'
    /// own byte walks ([`dartq_source::FileTable::heap_bytes`],
    /// [`dartq_source::StringTable::heap_bytes`]), the package
    /// tables, the SDK snapshot's flat faces, the resolved
    /// options, the feature-grants memo, and the L3 content-store.
    /// Read-only and O(residency + deps + interning); the daemon's
    /// `dartq/memory` face answers with it under the same env probe as
    /// the cold analyze.
    #[doc(hidden)]
    #[must_use]
    pub fn memory_report_full(&self) -> Vec<(&'static str, u64, &'static str)> {
        // The state face's `structural_tables` row is the coarse
        // `files × 256 + strings × 93` estimator the budget ladder reports
        // (#1887). The exact FileTable/StringTable walks below supersede it,
        // so the estimate is dropped rather than double-counted here.
        let mut rows: Vec<(&'static str, u64, &'static str)> = self
            .state
            .memory_report()
            .into_iter()
            .filter(|(family, _, _)| *family != "structural_tables")
            .collect();
        rows.extend(self.state.deps.memory_bytes());
        for (family, bytes) in self.state.files.heap_bytes() {
            rows.push((family, bytes, "exact"));
        }
        for (family, bytes) in self.state.strings.heap_bytes() {
            rows.push((family, bytes, "exact"));
        }
        // The package-identity and URI-resolution faces' own shells; their
        // string payloads ride the StringTable (counted there) or the file
        // paths (counted in the FileTable walk). Counted shallow here —
        // exact over owned columns.
        rows.push((
            "packages_rows",
            (self.state.packages.len() * std::mem::size_of::<dartq_package::PackageIdentity>())
                as u64,
            "est",
        ));
        rows.push((
            "options_entries",
            (self.state.options.capacity()
                * (std::mem::size_of::<(PathBuf, Arc<crate::analysis_options::AnalysisOptions>)>()
                    + 1)) as u64,
            "exact",
        ));
        rows
    }

    /// Exact byte footprint of the two postings directories (name →
    /// declaring files, name → libraries with resolved uses) plus the
    /// dependency tier's declaration directory — the S2 extension the RSS
    /// decomposition probe pins: hash slots at capacity plus each live
    /// row's reserved bytes ([`dartq_index::Postings::bytes`]).
    #[doc(hidden)]
    #[must_use]
    pub fn postings_bytes(&self) -> u64 {
        (self.state.decl_postings.bytes()
            + self.state.ref_postings.bytes()
            + self.state.deps.decl_postings.bytes()) as u64
    }

    /// The library owning `file` (defining or part), if resident.
    #[must_use]
    pub fn library_of(&self, file: FileId) -> Option<LibraryId> {
        self.state.library_of_file.get(&file).copied()
    }

    /// The defining file of a live library. Singleton convention
    ///: a singleton library's sole member is its
    /// defining file — the face the incremental oracle's `invalidated` →
    /// defining-path projection reads through.
    #[must_use]
    pub fn library_defining_file(&self, library: LibraryId) -> Option<FileId> {
        self.state.libraries.info(library).map(|info| info.defining)
    }

    /// Live libraries with their member files (defining first, then parts
    /// in directive order).
    #[must_use]
    pub fn libraries(&self) -> Vec<(LibraryId, Vec<FileId>)> {
        self.state
            .libraries
            .iter_infos()
            .map(|(id, info)| (id, pipeline::member_files(info)))
            .collect()
    }

    /// Library-level import dependency graph, CSR form (GPU posture: flat
    /// `&[u32]` offsets/edges, zero-copy exportable).
    #[must_use]
    pub fn library_import_graph(&self) -> CsrGraph {
        pipeline::library_import_csr(&self.state)
    }

    /// File-level directive reference graph, CSR form (same posture).
    #[must_use]
    pub fn file_reference_graph(&self) -> CsrGraph {
        pipeline::file_reference_csr(&self.state)
    }

    /// The generation header facts snapshots key on: the
    /// container format version, the engine's `FACTS_SEMANTIC_VERSION`,
    /// the SDK identity, the package-graph fingerprint, and the context
    /// salt (the remaining fork dimensions — the analyzer build (#3113),
    /// the context root, target, declared variables, analysis options).
    /// The same header drives `SnapshotStore::load` at warm start and
    /// `save` at flush; callers never derive it by hand.
    #[must_use]
    pub fn snapshot_header(&self) -> GenerationHeader {
        generation_header(
            &self.state.sdk,
            &self.state.target,
            &self.state.packages,
            &self.context_root,
            &self.state.declared_variables,
        )
    }

    /// Writes the resident facts into `store` as one generation — the M3
    /// flush face the daemon calls after analyze. One [`Entry`] per
    /// distinct `(content, feature, semantic)` identity over residency,
    /// under [`Self::snapshot_header`]. The entry key is path-free, so
    /// same-content files share one payload (the path-smallest file's — a
    /// deterministic pick, so an unchanged workspace's re-save leaves
    /// entry frames, and their files, byte-identical). The remap slices
    /// stay empty: the facts payload is self-contained (per-entry string
    /// slices and file paths), so no generation-wide id space is needed.
    ///
    /// The flush is O(changed), not O(residency) (#1386): keys the store
    /// already holds under the current tables stamp
    /// ([`SnapshotStore::written_keys`]) are claimed in the manifest but
    /// never projected — within a generation the payload is a pure
    /// function of the key, so their frames on disk are already exact and
    /// the projection, the encode, and the incumbent read are all skipped.
    /// Only facts that moved since the store last recorded their key (and
    /// keys the store has no record of, e.g. a cold store's first flush)
    /// pay [`PersistedFacts::of`].
    ///
    /// # Errors
    ///
    /// Propagates [`SaveError`] — a failed flush is a future miss (the
    /// accelerator invariant), never a correctness loss.
    pub fn save_facts_snapshot(&self, store: &SnapshotStore) -> Result<usize, SaveError> {
        let header = self.snapshot_header();
        let tables = RemapTables::default();
        let mut files: Vec<FileId> = self.state.residency.keys().copied().collect();
        files.sort_unstable_by(|a, b| {
            let path = |file: FileId| {
                self.state
                    .files
                    .path(file)
                    .map_or(&[][..], |path| path.as_os_str().as_encoded_bytes())
            };
            path(*a).cmp(path(*b))
        });
        // The manifest walk: one slot per distinct key, in path order —
        // the first occurrence's facts are the deterministic payload pick.
        // Projection is deferred past the store query so only unrecorded
        // keys pay it.
        let mut unique: Vec<(EntryKey, &state::UnitFacts)> = Vec::with_capacity(files.len());
        let mut claimed: FxHashSet<EntryKey> = FxHashSet::default();
        for file in files {
            let facts = &self.state.residency[&file];
            let key = l1::facts_key(&self.state.grants(), file, facts.content());
            let key = EntryKey {
                content_hash: *key.content.as_bytes(),
                feature_fingerprint: key.feature_fingerprint,
                semantic_version: key.semantic_version,
            };
            if claimed.insert(key) {
                unique.push((key, facts));
            }
        }
        let keys: Vec<EntryKey> = unique.iter().map(|(key, _)| *key).collect();
        let written: FxHashSet<EntryKey> = store
            .written_keys(&header, &tables, &keys)
            .into_iter()
            .collect();
        let changed: Vec<Entry<PersistedFacts>> = unique
            .iter()
            .filter(|(key, _)| !written.contains(key))
            .map(|(key, facts)| Entry {
                key: *key,
                payload: PersistedFacts::of(facts, &self.state.strings, &self.state.files),
            })
            .collect();
        store.save_delta(&header, &tables, &keys, &changed)?;
        Ok(keys.len())
    }

    /// Warm start (the M3 load face): stages a loaded facts generation for
    /// the apply's lookups. Staging is keyed by the entry triple; the apply's
    /// lookup IS the content-hash verification — an entry serves only a file
    /// whose live content id equals the key's hash, and a served entry is
    /// claimed (removed) at that moment (#1387): entries no batch claims
    /// stay staged for a later one — a file reverting to staged content is
    /// exactly the undo hit the retention keeps — until the budget's tier-3
    /// shed or the next ingest replaces them. Ingestion never touches
    /// residency (#377). The loaded header and remap tables are the store's
    /// match gate — consumed by `load`, not needed here.
    ///
    /// The ingest *replaces* the staged generation instead of extending it:
    /// every superseded payload (a key the new snapshot does not re-stage)
    /// leaves at the refresh, so repeated ingests can never pile staging
    /// maps under a long-lived daemon — the pile's only other exit was the
    /// armed budget's 2 GiB tier-3, far above the staging face. Retention
    /// is per generation: this ingest's unclaimed entries stand across
    /// applies until claimed, shed, or replaced by the next ingest, which
    /// is the documented exit list. `WARM_START_STAGING_CAP` bounds a
    /// single pathological snapshot the same way; identities past the cap
    /// skip staging (an accelerator miss, never an output change).
    ///
    /// Returns the number of staged entries.
    pub fn ingest_facts_snapshot(&mut self, snapshot: Snapshot<PersistedFacts>) -> usize {
        let mut staging: FxHashMap<EntryKey, PersistedFacts> = FxHashMap::default();
        for entry in snapshot.entries.into_iter().take(WARM_START_STAGING_CAP) {
            staging.insert(entry.key, entry.payload);
        }
        let staged = staging.len();
        self.state.warm_start = staging;
        staged
    }
}

/// What one [`Engine::apply_pending`] changed.
#[derive(Debug, Default)]
pub struct AffectedReport {
    /// Files whose `ContentId` differed from residency (gate passed, work done).
    pub changed: Vec<FileId>,
    /// Files removed by this apply.
    pub removed: Vec<FileId>,
    /// Post-closure dirty library set (what analyze must recompute).
    pub invalidated: Vec<LibraryId>,
}

/// Discovery counters.
#[derive(Debug, Default)]
pub struct DiscoveryStats {
    /// Discovered `.dart` files.
    pub file_count: usize,
    /// Total lines across the discovered set.
    pub loc_total: u64,
    /// Discovered-but-rejected `.dart` files: each exceeds the engine's
    /// 32-bit span capacity ([`dartq_source::MAX_SOURCE_BYTES`]) and never
    /// enters the set (not interned, not analyzed — the exclusion
    /// posture). The faces surface these as stderr notices; the counts
    /// above never include them.
    pub oversized: Vec<PathBuf>,
}

/// Flat CSR arrays: `offsets[i]..offsets[i+1]` slice `edges` for node `i`.
/// Both views are plain `&[u32]` — the zero-copy export face for external
/// compute backends.
#[derive(Debug, Clone, Default)]
pub struct CsrGraph {
    offsets: Vec<u32>,
    edges: Vec<u32>,
}

impl CsrGraph {
    /// Per-node start offsets; `nodes() + 1` entries.
    #[must_use]
    pub fn offsets(&self) -> &[u32] {
        &self.offsets
    }

    /// Packed adjacency targets.
    #[must_use]
    pub fn edges(&self) -> &[u32] {
        &self.edges
    }

    /// Number of nodes.
    #[must_use]
    pub fn nodes(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// Edge count.
    #[must_use]
    pub fn len_edges(&self) -> usize {
        self.edges.len()
    }
}

/// Read-only view of one library for the semantic diagnostics seam — the
/// context #120/#121 diagnose against (semantic crate's assumption contract
/// documents what these fields guarantee). The per-unit faces a
/// `dartq_semantic::diagnose_with` fold needs ride here: source text
/// ([`LibraryView::store`] + the facts' content ids) and the token table
/// (the persisted scan face of [`LibraryView::scanned`], filled by the
/// apply-phase recompute — a miss re-derives the identical face locally).
pub struct LibraryView<'a> {
    /// The engine library id.
    pub library: LibraryId,
    /// Member files: defining first, then parts in directive order.
    pub files: &'a [FileId],
    /// The interned library graph over the current analysis set.
    pub graph: &'a dartq_resolution::LibraryGraph,
    /// This library's id in [`LibraryView::graph`].
    pub graph_library: dartq_resolution::LibraryId,
    /// The shared string intern table (resolve `StringId`s against it).
    pub strings: &'a dartq_source::StringTable,
    /// Every resident file's facts: directives, element model, syntax
    /// diagnostics, line index. Read-only snapshot.
    pub facts: &'a FxHashMap<FileId, Arc<UnitFacts>>,
    /// The SDK snapshot (`dart:` library support queries).
    pub sdk: &'a SdkSnapshot,
    /// The content store backing the facts' content ids (per-unit source).
    pub store: &'a (dyn dartq_source::SourceStore + Send + Sync),
    /// The package identity table (per-file language version source).
    pub packages: &'a PackageTable,
    /// The interned paths (file → path for the package attribution).
    pub file_table: &'a FileTable,
    /// The memoized per-file experiment grants (audit #708 P2-1): a local
    /// re-scan on a scanned-face miss merges the same whitelist the apply
    /// recompute did, so the re-derived face is identical.
    pub grants: &'a FeatureGrants,
    /// The import namespaces of the current graph (built once per graph
    /// generation).
    pub namespaces: &'a dartq_resolution::Namespaces,
    /// The element models of every resident file, indexed by [`FileId`] —
    /// built once per analyze over the whole residency and shared by every
    /// per-library fold (#775). Entries are the facts' own `Arc`s, so the
    /// share costs refcount bumps, never clones.
    pub index: &'a dartq_semantic::ElementIndex,
    /// The per-library resolved-type snapshot (#2204 phase A): one
    /// `dartq_types` table + hierarchy + name registry over the whole
    /// residency's element index, built once per analyze beside
    /// `index` and shared by every per-unit fold through the flow layer's
    /// `TypeOps` seam. `None` when the analyze resolved no element index
    /// (the incremental-diagnosis path keeps the name-level default).
    pub types: Option<&'a dartq_semantic::LibraryTypes>,
    /// The language-strictness modes governing the library (the defining
    /// file's analysis options, `unwrap_or(false)` per flag — the official
    /// off posture): the `analyzer.language.strict-*` config → gate face
    /// (#588 item 4, consumed by `dartq_semantic::diagnose_with`).
    pub strict: dartq_semantic::StrictModes,
    /// The member files' persisted scan faces (token table + settled
    /// feature set, keyed by [`FileId`]); entries exist for cache hits the
    /// engine resolved before the call. A missing entry means the fold
    /// derives the face itself (`l1::scan_unit`) — the map never blocks a
    /// diagnoser that scans its own tokens.
    pub scanned: FxHashMap<FileId, Arc<crate::state::ScannedFace>>,
    /// The per-library `class-modifiers` posture (#1294): each live
    /// library's defining file's settled language version (the `@dart`
    /// override applied) resolved through the feature registry
    /// (`class-modifiers`, `enabledIn: 3.0.0`), built once per analyze
    /// beside the element index. Libraries absent from the map answer the
    /// modern posture ([`dartq_resolution::LibraryClassModifiers`]).
    pub class_modifiers: &'a dartq_resolution::LibraryClassModifiers,
    /// The default fold's member-level memo handle (#1384): the engine's
    /// fold map plus this library's identity inputs (graph generation,
    /// cycle fingerprint, strict modes, posture epoch). The shipped
    /// [`semdiag::Diagnoser`] consults it per member; a custom diagnoser
    /// that folds differently simply ignores it. Crate-internal — external
    /// diagnosers consume the view read-only.
    pub(crate) memo: crate::semdiag::MemoHandle<'a>,
    /// The residency-pairing degrade log (stability lane #1459): the fold
    /// records the members it skips on a residency/store pairing miss (a
    /// bounded, deduped row per (file, face) pair). Crate-internal, same
    /// discipline as [`LibraryView::memo`].
    pub(crate) degrades: &'a crate::state::ResidencyDegrades,
    /// The analyze's cancellation token: the fold's member loop polls it
    /// on a [`crate::cancel::Checkpoint`] cadence so a flip mid-library
    /// stops the fold instead of waiting out the whole recompute. The
    /// caller treats a fired token as the run's early exit, so a
    /// diagnoser that returns early on it never publishes a partial
    /// product. Crate-internal, same discipline as
    /// [`LibraryView::memo`].
    pub(crate) cancel: &'a CancellationToken,
}

/// The semantic diagnostics plug point (#120/#121).
///
/// The engine ships the default implementor ([`semdiag::Diagnoser`], folding
/// `dartq_semantic::diagnose_with`); a caller may substitute its own. Per-library
/// calls arrive on the batch fan-out workers, so implementations must be
/// `Send + Sync` and stateless across calls; diagnostics append into `out`
/// and carry no ordering obligations (the engine sorts canonically). Rows
/// are refcounted (#1501): appends cost a bump against rows the engine
/// already owns (the facts' syntax rows, the member-fold memo's products),
/// and freshly built rows wrap once in [`Arc::new`] — the engine's stores
/// share those bytes instead of copying them.
pub trait SemanticDiagnoser: Send + Sync {
    /// Appends this library's semantic diagnostics to `out`. The view
    /// arrives by reference — one call may be followed by
    /// [`Self::member_refs`] over the same view.
    fn diagnose_library(&self, library: &LibraryView<'_>, out: &mut Vec<Arc<Diagnostic>>);

    /// The library's semantically resolved member-access reference rows
    /// (#2618): one handle per member file, read after
    /// [`Self::diagnose_library`] ran for the library (the default
    /// implementor serves them from the same member-fold memo the
    /// diagnostics came from — no re-fold, one hash probe per member). The
    /// rows fold into the library's reference surface beside the
    /// parser-level sites; the default — no rows — is the
    /// custom-diagnoser degradation (a substituting fold that publishes
    /// nothing leaves the surface at its parser-level reach).
    fn member_refs(
        &self,
        _library: &LibraryView<'_>,
    ) -> Vec<(FileId, std::sync::Arc<[dartq_semantic::MemberRef]>)> {
        Vec::new()
    }
}

/// The M1 default store constructor.
#[must_use]
pub fn memory_store() -> Box<dyn SourceStore + Send + Sync> {
    Box::new(MemorySourceStore::new())
}

/// The file-backed CAS store constructor (`MmapSourceStore`): loaded files
/// ride read-only memory mappings — canonical text never copied off the
/// page cache, identical contents held once. The workspace-load default;
/// heap-only deployments (sandboxed test fixtures, overlay-only sessions)
/// keep [`memory_store`].
#[must_use]
pub fn mmap_store() -> Box<dyn SourceStore + Send + Sync> {
    Box::new(MmapSourceStore::new())
}

/// A store wired to `pool`: every distinct content the engine puts lands in
/// the pool's shared storage, so N contexts constructed over one pool hold
/// each content exactly once between them (the shared content store —
/// the multi-context RSS face). Reads stay zero-copy through the context's
/// own view; each context's GC drops only its own handles, and the pool
/// reclaims storage no context references anymore (reference-counted
/// sweep, amortized on fresh insertions).
///
/// The daemon passes one [`ContentPool`] to every context's
/// [`EngineConfig::store`] this way; standalone engines keep
/// [`memory_store`].
#[must_use]
pub fn pooled_memory_store(pool: &ContentPool) -> Box<dyn SourceStore + Send + Sync> {
    Box::new(PooledSourceStore::new(pool))
}

/// The pooled store's mmap-backed sibling (`PooledMappedSourceStore`): same
/// cross-context dedup contract as [`pooled_memory_store`] — every context
/// wired to one [`MappedContentPool`] holds each distinct content exactly
/// once, through one refcounted slot — but a [`SourceText`] mapping lease
/// is shared into the pool instead of copied, so canonical file text stays
/// on evictable page-cache pages rather than the anonymous heap. The
/// daemon's opt-in shared-store posture; [`pooled_memory_store`] remains
/// the heap-only default.
#[must_use]
pub fn pooled_mmap_store(pool: &MappedContentPool) -> Box<dyn SourceStore + Send + Sync> {
    Box::new(PooledMappedSourceStore::new(pool))
}

/// The YAML-face ignore-comment suppression table (`IgnoreInfo.forYaml`,
/// upstream Dart SDK source,
/// `pkg/analyzer/lib/src/ignore_comments/ignore_info.dart` :145-166):
/// `# ignore: name, name` entries suppress by 1-based line — an entry
/// alone on its line suppresses the NEXT line (:157, `beforeComment`
/// empty) — plus file-wide `# ignore_for_file:` entries. The pubspec
/// validator face and the pubspec lint face share it.
pub struct YamlIgnores {
    on_line: FxHashMap<u32, Vec<String>>,
    for_file: Vec<String>,
}

impl YamlIgnores {
    /// Parses the ignore entries of one YAML file's text.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut info = Self {
            on_line: FxHashMap::default(),
            for_file: Vec::new(),
        };
        for (index, line) in text.lines().enumerate() {
            let line_no = saturate_slot_u32(index) + 1;
            if let Some((before, names)) = yaml_ignore_entry(line, "ignore:") {
                // Alone on the line -> the next line (ignore_info.dart:157).
                let target = if before.trim().is_empty() {
                    line_no + 1
                } else {
                    line_no
                };
                info.on_line.entry(target).or_default().extend(names);
            }
            if let Some((_, names)) = yaml_ignore_entry(line, "ignore_for_file:") {
                info.for_file.extend(names);
            }
        }
        info
    }

    /// Whether a diagnostic named `name` reported on 1-based `line` is
    /// suppressed (`_ignoredAt`, ignore_info.dart:186-212; the entries'
    /// `_matches`, :39-52 — a citation equals the code's name or resolves
    /// through its lowercased `uniqueName` spelling).
    #[must_use]
    pub fn ignored(&self, line: u32, name: &str) -> bool {
        let cites = |entry: &String| {
            entry.eq_ignore_ascii_case(name)
                || crate::analysis_options::known_error_codes::canonical_name(
                    &entry.to_ascii_lowercase(),
                )
                .is_some_and(|canonical| canonical.eq_ignore_ascii_case(name))
        };
        self.for_file.iter().any(cites)
            || self
                .on_line
                .get(&line)
                .is_some_and(|entries| entries.iter().any(cites))
    }
}

/// The `#`-commented marker entry of one YAML line: the text before the
/// `#` run, and the name list after the marker. The official regexes'
/// greedy `.*` reads the LAST `#` run the rest still matches from; the
/// scan keeps the last candidate the same way.
fn yaml_ignore_entry<'a>(line: &'a str, marker: &str) -> Option<(&'a str, Vec<String>)> {
    let bytes = line.as_bytes();
    let mut found = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'#' {
            continue;
        }
        let mut j = i;
        while j < bytes.len() && bytes[j] == b'#' {
            j += 1;
        }
        let mut k = j;
        while k < bytes.len() && bytes[k] == b' ' {
            k += 1;
        }
        if line[k..].starts_with(marker) {
            found = Some((&line[..i], &line[k + marker.len()..]));
        }
    }
    found.map(|(before, rest)| {
        (
            before,
            rest.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect(),
        )
    })
}

/// One Dart-file ignore-comment citation: a diagnostic name, a `type=`
/// family, or a plugin-qualified `plugin/name` pair (the `ignoredElements`
/// walk, upstream Dart SDK source,
/// `pkg/analyzer/lib/src/ignore_comments/ignore_info.dart` :292-472).
#[derive(Debug, PartialEq, Eq)]
enum DartIgnoreEntry {
    /// The lowercased citation (`IgnoredDiagnosticName` — the constructor
    /// lowercases, ignore_info.dart:35-36).
    Name(String),
    /// The lowercased `type=<family>` family (`IgnoredDiagnosticType`).
    Type(String),
    /// `plugin/name` — an `IgnoredDiagnosticName` carrying a `pluginName`,
    /// which never matches a non-plugin row (:40-42); parsed to keep the
    /// citation walk's shape, dead weight for the engine's non-plugin rows.
    Plugin(String, String),
}

impl DartIgnoreEntry {
    /// The citation-vs-row match (`_matches`, ignore_info.dart:39-76): a
    /// name citation equals the row's code name, or its lowercased
    /// `uniqueName` spelling resolves to the code through the registry
    /// aliases ([`known_error_codes::canonical_name`], :44-51 — the
    /// `uniqueName` compared after its first period); a `type=` citation
    /// matches hint, lint, and static-warning rows only (:67-76 — errors
    /// and syntactic codes match no family).
    fn matches(&self, name: &str, dtype: DiagnosticType) -> bool {
        match self {
            Self::Name(citation) => {
                citation.eq_ignore_ascii_case(name)
                    || crate::analysis_options::known_error_codes::canonical_name(citation)
                        .is_some_and(|canonical| canonical.eq_ignore_ascii_case(name))
            }
            Self::Type(family) => match dtype {
                DiagnosticType::Hint => family == "hint",
                DiagnosticType::Lint => family == "lint",
                DiagnosticType::StaticWarning => family == "warning",
                _ => false,
            },
            Self::Plugin(..) => false,
        }
    }
}

/// The Dart-file ignore-comment suppression table (`IgnoreInfo.forDart`,
/// upstream Dart SDK source,
/// `pkg/analyzer/lib/src/ignore_comments/ignore_info.dart` :118-141):
/// `// ignore:` / `/// ignore:` citations suppress by 1-based line — a
/// comment alone on its line targets the NEXT line (:123-133) — plus `//
/// ignore_for_file:` entries file-wide (the for-file head tolerates no
/// extra-slash run, :259-263, unlike the line form :226-229). Citations
/// exist only in real line comments: the walk tracks the scanner's string
/// and block-comment states, so an `ignore:` spelling inside a literal or
/// a block comment never cites.
#[derive(Default)]
pub(crate) struct DartIgnores {
    /// 1-based line -> citations (`ignore:` heads).
    on_line: FxHashMap<u32, Vec<DartIgnoreEntry>>,
    /// `ignore_for_file:` citations.
    for_file: Vec<DartIgnoreEntry>,
}

/// One nesting frame of the citation walk's string state: inside a literal,
/// or inside a `${...}` interpolation hole of one (holes hold code again —
/// nested literals included).
#[derive(Clone, Copy)]
enum StringFrame {
    Str { quote: u8, triple: bool, raw: bool },
    Interp { depth: u32 },
}

impl DartIgnores {
    /// Whether a row named `name` (the lowercase code name) of family
    /// `dtype` reported on 1-based `line` is suppressed (`_ignoredAt`,
    /// :186-212).
    pub(crate) fn ignored(&self, line: u32, name: &str, dtype: DiagnosticType) -> bool {
        self.for_file.iter().any(|entry| entry.matches(name, dtype))
            || self
                .on_line
                .get(&line)
                .is_some_and(|entries| entries.iter().any(|entry| entry.matches(name, dtype)))
    }

    /// Parses one Dart file's ignore comments: a single byte walk holding
    /// the scanner's string/comment states, feeding every line comment's
    /// lexeme to the head classifiers.
    pub(crate) fn parse(text: &str) -> Self {
        let mut info = Self::default();
        let bytes = text.as_bytes();
        let mut i = 0usize;
        // 1-based line of `i`, and its line's first byte — the alone-on-its
        // line test's window.
        let (mut line, mut line_start) = (1u32, 0usize);
        let mut stack: Vec<StringFrame> = Vec::new();
        while i < bytes.len() {
            if let Some(&frame) = stack.last() {
                match frame {
                    StringFrame::Interp { depth } => {
                        stack.pop();
                        match bytes[i] {
                            b'{' => {
                                stack.push(StringFrame::Interp { depth: depth + 1 });
                                i += 1;
                            }
                            b'}' => {
                                // Depth 1 is the hole's own brace: closing
                                // it resumes the string (the frame below).
                                if depth > 1 {
                                    stack.push(StringFrame::Interp { depth: depth - 1 });
                                }
                                i += 1;
                            }
                            b'\n' => {
                                line += 1;
                                line_start = i + 1;
                                i += 1;
                            }
                            b'\'' | b'"' => {
                                let (quote, triple) = quote_run(bytes, i);
                                let raw = raw_prefix(bytes, i);
                                i += if triple { 3 } else { 1 };
                                stack.push(StringFrame::Interp { depth });
                                stack.push(StringFrame::Str { quote, triple, raw });
                            }
                            _ => {
                                stack.push(StringFrame::Interp { depth });
                                i += 1;
                            }
                        }
                    }
                    StringFrame::Str { quote, triple, raw } => {
                        let b = bytes[i];
                        if !triple && b == b'\n' {
                            // Unterminated single-line literal: the scanner
                            // recovers at the line end; so does the walk.
                            stack.pop();
                            line += 1;
                            line_start = i + 1;
                            i += 1;
                        } else if b == b'\\' && !raw {
                            i += 1;
                            if i < bytes.len() {
                                if bytes[i] == b'\n' {
                                    line += 1;
                                    line_start = i + 1;
                                }
                                i += 1;
                            }
                        } else if b == b'$' && !raw && bytes.get(i + 1) == Some(&b'{') {
                            stack.push(StringFrame::Interp { depth: 1 });
                            i += 2;
                        } else if b == quote
                            && (!triple
                                || (bytes.get(i + 1) == Some(&quote)
                                    && bytes.get(i + 2) == Some(&quote)))
                        {
                            stack.pop();
                            i += if triple { 3 } else { 1 };
                        } else {
                            if b == b'\n' {
                                line += 1;
                                line_start = i + 1;
                            }
                            i += 1;
                        }
                    }
                }
                continue;
            }
            match bytes[i] {
                b'/' if bytes.get(i + 1) == Some(&b'/') => {
                    // The line comment's lexeme runs to the line end; its
                    // alone-on-its-line test reads the bytes before the `//`
                    // (forDart :123-133's `beforeMatch`).
                    let end = bytes[i..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map_or(bytes.len(), |at| i + at);
                    let target = if text[line_start..i].trim().is_empty() {
                        line + 1
                    } else {
                        line
                    };
                    parse_ignore_lexeme(&text[i..end], target, &mut info);
                    i = end;
                }
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    // Block comments nest; their content never cites
                    // (`isIgnoreComment` requires a `//` head, :217-245).
                    let mut depth = 1u32;
                    i += 2;
                    while i < bytes.len() && depth > 0 {
                        match bytes[i] {
                            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                                depth += 1;
                                i += 2;
                            }
                            b'*' if bytes.get(i + 1) == Some(&b'/') => {
                                depth -= 1;
                                i += 2;
                            }
                            b'\n' => {
                                line += 1;
                                line_start = i + 1;
                                i += 1;
                            }
                            _ => i += 1,
                        }
                    }
                }
                b'\n' => {
                    line += 1;
                    line_start = i + 1;
                    i += 1;
                }
                b'\'' | b'"' => {
                    let (quote, triple) = quote_run(bytes, i);
                    let raw = raw_prefix(bytes, i);
                    i += if triple { 3 } else { 1 };
                    stack.push(StringFrame::Str { quote, triple, raw });
                }
                _ => i += 1,
            }
        }
        info
    }
}

/// The quote character and triple-ness of the string literal opening at
/// `bytes[at]` (`'` or `"`; three equal quotes open a triple form).
fn quote_run(bytes: &[u8], at: usize) -> (u8, bool) {
    let quote = bytes[at];
    let triple = bytes.get(at + 1) == Some(&quote) && bytes.get(at + 2) == Some(&quote);
    (quote, triple)
}

/// Whether the string whose opening quotes sit at `at` carries a standalone
/// `r` raw prefix — the byte before the quotes is `r` and itself not an
/// identifier continuation (Dart's raw spelling is the lowercase `r` only).
fn raw_prefix(bytes: &[u8], at: usize) -> bool {
    at >= 1
        && bytes[at - 1] == b'r'
        && (at < 2 || (!bytes[at - 2].is_ascii_alphanumeric() && bytes[at - 2] != b'_'))
}

/// Classifies one line-comment lexeme and records its citations
/// (`isIgnoreComment`/`isIgnoreForFileComment` heads, `ignore_info.dart`
/// :217-289): the line form tolerates any extra-slash run before the
/// spaces, the for-file form exactly `//`.
fn parse_ignore_lexeme(lexeme: &str, line: u32, info: &mut DartIgnores) {
    let body = lexeme.strip_prefix("//").expect("line comment lexeme");
    let line_form = body.trim_start_matches('/').trim_start();
    let for_file_form = body.trim_start();
    if let Some(rest) = line_form.strip_prefix("ignore:") {
        info.on_line
            .entry(line)
            .or_default()
            .extend(citations(rest));
    } else if let Some(rest) = for_file_form.strip_prefix("ignore_for_file:") {
        info.for_file.extend(citations(rest));
    }
}

/// Whether `b` is the whitespace the citation walk skips (Dart
/// `isWhitespace` minus the line breaks a lexeme cannot contain).
fn citation_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | 0x0B | 0x0C)
}

/// The comma-separated citations after an ignore head (the
/// `ignoredElements` walk, ignore_info.dart:292-472): words of
/// `[A-Za-z_][A-Za-z0-9_]*`, `type=<family>` forms, `plugin/name` pairs.
/// The list continues only through commas; everything after the first
/// non-conforming character is unstructured comment text (`IgnoredDiagnosticComment`,
/// :15-24 — never matching, so the walk simply stops).
fn citations(rest: &str) -> Vec<DartIgnoreEntry> {
    let mut entries = Vec::new();
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    loop {
        while i < bytes.len() && citation_space(bytes[i]) {
            i += 1;
        }
        let Some(&b) = bytes.get(i) else {
            return entries;
        };
        // A word starts with a letter or underscore (:308-313); anything
        // else ends the citation list.
        if !b.is_ascii_alphabetic() && b != b'_' {
            return entries;
        }
        let word_start = i;
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let word = &rest[word_start..i];
        if word.eq_ignore_ascii_case("type") {
            while i < bytes.len() && citation_space(bytes[i]) {
                i += 1;
            }
            if bytes.get(i) != Some(&b'=') {
                return entries;
            }
            i += 1;
            while i < bytes.len() && citation_space(bytes[i]) {
                i += 1;
            }
            let Some(&b) = bytes.get(i) else {
                return entries;
            };
            if !b.is_ascii_alphabetic() && b != b'_' {
                return entries;
            }
            let family_start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            // The family word must end at whitespace or a comma (:372-387).
            if i < bytes.len() && !citation_space(bytes[i]) && bytes[i] != b',' {
                return entries;
            }
            entries.push(DartIgnoreEntry::Type(
                rest[family_start..i].to_ascii_lowercase(),
            ));
        } else {
            let head = word.to_ascii_lowercase();
            if bytes.get(i) == Some(&b'/') {
                // `plugin/name` (:398-423): the first word is the plugin
                // name, the second the diagnostic name.
                i += 1;
                let Some(&b) = bytes.get(i) else {
                    return entries;
                };
                if !b.is_ascii_alphabetic() && b != b'_' {
                    return entries;
                }
                let name_start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                entries.push(DartIgnoreEntry::Plugin(
                    head,
                    rest[name_start..i].to_ascii_lowercase(),
                ));
            } else {
                // The name must end at whitespace or a comma (:424-439 — a
                // URL like `ignore: http://x` cites nothing).
                if i < bytes.len() && !citation_space(bytes[i]) && bytes[i] != b',' {
                    return entries;
                }
                entries.push(DartIgnoreEntry::Name(head));
            }
        }
        // The list continues only through a comma (:450-469).
        while i < bytes.len() && citation_space(bytes[i]) {
            i += 1;
        }
        if bytes.get(i) != Some(&b',') {
            return entries;
        }
        i += 1;
    }
}

/// #3045 pins: the part/part-of family and non-library import/export
/// emitters, locked to the `dart analyze` 3.13.7 oracle rows.
#[cfg(test)]
#[path = "ticket_3045_tests.rs"]
mod ticket_3045_tests;

/// #3066 pins: the `uri_does_not_exist` emitter faces, locked to the
/// `dart analyze` 3.13.7 oracle rows.
#[cfg(test)]
#[path = "ticket_3066_tests.rs"]
mod ticket_3066_tests;

/// #3103 pins: the directive recovery boundary — a `;`-less directive must
/// not swallow the next directive head, locked to the `dart analyze` 3.13.7
/// oracle rows.
#[cfg(test)]
#[path = "ticket_3103_tests.rs"]
mod ticket_3103_tests;

/// #3114 pins: the library / `part of` dotted-name walk ends at the
/// qualified-name boundary — an unterminated `library` directive must not
/// swallow the following directive head into its name.
#[cfg(test)]
#[path = "ticket_3114_tests.rs"]
mod ticket_3114_tests;

/// #3146 pins: `duplicate_definition` statement-list rows — the fold must
/// drop only the rows the `l1` bake re-issues, never the staged
/// statement-list duplicates.
#[cfg(test)]
#[path = "ticket_3146_tests.rs"]
mod ticket_3146_tests;

/// #3403 pins: pseudo keywords in directive name slots — `is_name_token`
/// takes them like identifiers (upstream `ensureIdentifier`'s
/// `next.isIdentifier`), so `show`/`hide` clauses read pseudo-keyword
/// names instead of dropping them.
#[cfg(test)]
#[path = "ticket_3403_tests.rs"]
mod ticket_3403_tests;

/// #3658 pins: the `unused_import` release path — element attribution,
/// per-file row mapping, and the non-library gate, locked to the
/// `dart analyze` 3.13.7 oracle rows.
#[cfg(test)]
#[path = "ticket_3658_tests.rs"]
mod ticket_3658_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    use dartq_language::Feature;
    use dartq_pub::{LockFile, Pubspec, build_graph};

    /// A throwaway single-package workspace + synthetic core-only SDK — the
    /// l1/semdiag test fixture shape trimmed to what [`Engine::new`] binds —
    /// backing the public-facade tests.
    fn facade_engine() -> (PathBuf, Engine) {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "dartq-engine-facade-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let write = |relative: &str, content: &str| {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, content).expect("file");
        };
        write(
            "pubspec.yaml",
            "name: t\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\n",
        );
        write(
            "pubspec.lock",
            "packages: {}\nsdks:\n  dart: \">=3.5.0 <4.0.0\"\n",
        );
        write(
            ".dart_tool/package_config.json",
            r#"{"configVersion": 2, "packages": [{"name": "t", "rootUri": "../", "languageVersion": "3.5"}], "generator": "pub"}"#,
        );
        write("sdk/version", "3.13.1\n");
        write(
            "sdk/lib/libraries.json",
            r#"{"vm": {"libraries": {"core": {"uri": "core/core.dart"}}}}"#,
        );
        write(
            "sdk/lib/_internal/allowed_experiments.json",
            r#"{"version": 1, "experimentSets": {"sdkExperiments": []}, "sdk": {"default": {"experimentSet": "sdkExperiments"}}, "packages": {}}"#,
        );
        // Canonicalize before the pub faces resolve it (the #287 spelling
        // universe — macOS /var vs /private/var).
        let root = root.canonicalize().expect("fixture root resolves");
        let engine = facade_engine_over(&root);
        (root, engine)
    }

    /// Assembles a fresh [`Engine`] over an existing facade fixture root —
    /// the same binding [`facade_engine`] lands on first assembly. The
    /// envelope tests re-assemble between legs to mirror the one-shot CLI
    /// flow (options location is assembly-time state; each run locates
    /// the options files fresh off disk).
    fn facade_engine_over(root: &Path) -> Engine {
        let config_dir = root.join(".dart_tool");
        let config = Arc::new(
            PackageConfig::parse(
                &std::fs::read_to_string(config_dir.join("package_config.json")).expect("config"),
            )
            .expect("valid config"),
        );
        let lock = LockFile::parse("packages: {}\nsdks:\n  dart: \">=3.5.0 <4.0.0\"\n")
            .expect("valid lock");
        let root_pubspec = Pubspec::parse("name: t\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\n")
            .expect("valid pubspec");
        let graph = build_graph(
            &config,
            &lock,
            &root_pubspec,
            &std::collections::BTreeMap::new(),
            None,
            &config_dir,
        )
        .expect("graph");
        Engine::new(EngineConfig {
            store: memory_store(),
            sdk: SdkSnapshot::load(&root.join("sdk"), None).expect("synthetic SDK loads"),
            packages: PackageTable::build(&config, &graph, &config_dir).expect("table"),
            pub_config: Arc::clone(&config),
            config_dir,
            context_roots: Vec::new(),
            semdiag: None,
            target: DEFAULT_TARGET.to_owned(),
            declared_variables: FxHashMap::default(),
            experiments: Vec::new(),
        })
        .expect("engine")
    }

    /// The answered-turn envelope's invalidation matrix, engine leg: a
    /// persisted record serves on an unchanged tree, and every
    /// stamp-domain face — a source edit, an appearing
    /// nested options file (appearance re-keys; a content edit moves only
    /// the stamp — the context-salt gap the envelope closes), a pubspec
    /// edit, a package-config edit — plus the header fork an options edit
    /// causes and the blob-eviction posture each demote to the miss the
    /// full path answers. The P0 stamp-domain-enumeration gate.
    #[test]
    fn answer_envelope_invalidates_on_every_stamp_domain_face() {
        let (root, mut engine) = facade_engine();
        std::fs::create_dir_all(root.join("lib")).expect("lib dir");
        std::fs::write(root.join("lib/main.dart"), "int main() => 1;\n").expect("seed");
        let cache = root.join("cache");
        engine
            .open_content_store(&store::StoreConfig {
                root: cache.clone(),
                size_limit: store::DEFAULT_SIZE_LIMIT,
            })
            .expect("store arms");
        engine.discover_workspace().expect("discover");
        let cancel = CancellationToken::default();
        engine.analyze(&[], &mut |_| {}, &cancel).expect("analyze");

        // The serving shape: the full-workspace ask, one face.
        let shape = AnswerShape::new(AnswerFace::AnalyzeLon, vec![]);
        let summary = AnswerSummary {
            files: 1,
            loc: 1,
            diagnostics: 0,
            libraries_analyzed: 1,
            libraries_from_cache: 0,
            has_error: false,
            has_warning: false,
            has_info: false,
        };

        // Persist under the read-time stamps; an unchanged tree serves the
        // exact bytes and summary back.
        let stamps = engine.stat_workspace();
        engine.persist_answer(&shape, stamps, b"rendered-v1", summary);
        match engine.probe_answer(&shape, &engine.stat_workspace()) {
            AnswerProbe::Hit {
                bytes,
                summary: hit,
            } => {
                assert_eq!(bytes, b"rendered-v1");
                assert_eq!(hit, summary);
            }
            AnswerProbe::Miss(reason) => panic!("quiet tree must hit: {reason:?}"),
        }

        // A source edit moves the stamp set — the P0 stale-serve face.
        std::fs::write(root.join("lib/main.dart"), "int main() => 2;\n").expect("edit");
        assert_eq!(
            engine.probe_answer(&shape, &engine.stat_workspace()),
            AnswerProbe::Miss(AnswerMiss::Stamps),
            "source edit re-renders"
        );
        // The re-rendered turn re-persists under the new stamps and hits
        // again (the touch posture: the sidecar is mutable).
        let stamps = engine.stat_workspace();
        engine.persist_answer(&shape, stamps, b"rendered-v2", summary);
        assert!(matches!(
            engine.probe_answer(&shape, &engine.stat_workspace()),
            AnswerProbe::Hit { .. }
        ));

        // An appearing nested options file re-keys the envelope (the
        // grants fingerprint folds the per-directory options experiments,
        // so the ask's inputs moved): options location is assembly-time,
        // so the next run — a fresh engine over the same tree, exactly
        // the one-shot CLI flow — locates it and probes under a key no
        // record holds.
        std::fs::write(
            root.join("lib/analysis_options.yaml"),
            "linter:\n  rules: []\n",
        )
        .expect("options");
        let mut reassembled = facade_engine_over(&root);
        reassembled
            .open_content_store(&store::StoreConfig {
                root: cache.clone(),
                size_limit: store::DEFAULT_SIZE_LIMIT,
            })
            .expect("store arms");
        reassembled.discover_workspace().expect("discover");
        assert_eq!(
            reassembled.probe_answer(&shape, &reassembled.stat_workspace()),
            AnswerProbe::Miss(AnswerMiss::NoRecord),
            "nested options appearance re-keys"
        );
        // The context-salt gap the design closes: a nested options
        // CONTENT edit moves no key input — the grants fold only
        // experiment flags, the salt only per-root files — so the
        // options_entries stamp is the only guard.
        let stamps = reassembled.stat_workspace();
        reassembled.persist_answer(&shape, stamps, b"rendered-v2", summary);
        assert!(matches!(
            reassembled.probe_answer(&shape, &reassembled.stat_workspace()),
            AnswerProbe::Hit { .. }
        ));
        std::fs::write(
            root.join("lib/analysis_options.yaml"),
            "linter:\n  rules:\n    - empty_statements\n",
        )
        .expect("options edit");
        assert_eq!(
            reassembled.probe_answer(&shape, &reassembled.stat_workspace()),
            AnswerProbe::Miss(AnswerMiss::Stamps),
            "nested options content edit invalidates"
        );

        // A root options edit forks the context salt — the header leg: the
        // derived key moves, so the sidecar reads as absent (no record
        // under the new key), never a stale serve.
        std::fs::remove_file(root.join("lib/analysis_options.yaml")).expect("clean");
        std::fs::write(root.join("analysis_options.yaml"), "linter:\n  rules: []\n").expect("root");
        assert_eq!(
            engine.probe_answer(&shape, &engine.stat_workspace()),
            AnswerProbe::Miss(AnswerMiss::NoRecord),
            "options edit forks the header"
        );
        std::fs::remove_file(root.join("analysis_options.yaml")).expect("clean");
        let stamps = engine.stat_workspace();
        engine.persist_answer(&shape, stamps, b"rendered-v2", summary);
        assert!(matches!(
            engine.probe_answer(&shape, &engine.stat_workspace()),
            AnswerProbe::Hit { .. }
        ));

        // A pubspec content edit (identity columns stand, bytes move).
        std::fs::write(
            root.join("pubspec.yaml"),
            "name: t\nversion: 0.2.0\nenvironment:\n  sdk: ^3.5.0\n",
        )
        .expect("pubspec");
        assert_eq!(
            engine.probe_answer(&shape, &engine.stat_workspace()),
            AnswerProbe::Miss(AnswerMiss::Stamps),
            "pubspec edit invalidates"
        );
        std::fs::write(
            root.join("pubspec.yaml"),
            "name: t\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\n",
        )
        .expect("restore");
        let stamps = engine.stat_workspace();
        engine.persist_answer(&shape, stamps, b"rendered-v2", summary);

        // A package_config edit.
        std::fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "t", "rootUri": "../", "languageVersion": "3.5"}], "generator": "dartq"}"#,
        )
        .expect("config edit");
        assert_eq!(
            engine.probe_answer(&shape, &engine.stat_workspace()),
            AnswerProbe::Miss(AnswerMiss::Stamps),
            "package_config edit invalidates"
        );

        // A vanished source file is a set move, not a stamp move — same
        // miss.
        std::fs::write(
            root.join("lib/extra.dart"),
            "int extra() => 3;\nint more() => 4;\n",
        )
        .expect("extra");
        let stamps = engine.stat_workspace();
        engine.persist_answer(&shape, stamps, b"rendered-v3", summary);
        assert!(matches!(
            engine.probe_answer(&shape, &engine.stat_workspace()),
            AnswerProbe::Hit { .. }
        ));
        std::fs::remove_file(root.join("lib/extra.dart")).expect("remove");
        assert_eq!(
            engine.probe_answer(&shape, &engine.stat_workspace()),
            AnswerProbe::Miss(AnswerMiss::Stamps),
            "file removal invalidates"
        );

        // Blob eviction: the sidecar stands, the store lost the bytes —
        // read-through failure is the miss, never a partial serve.
        std::fs::write(
            root.join("lib/extra.dart"),
            "int extra() => 3;\nint more() => 4;\n",
        )
        .expect("restore");
        let stamps = engine.stat_workspace();
        engine.persist_answer(&shape, stamps, b"rendered-v3", summary);
        let hex = dartq_source::content_hash(b"rendered-v3").to_string();
        let blob = cache.join("store").join(&hex[..2]).join(&hex);
        std::fs::remove_file(&blob).expect("evict");
        assert_eq!(
            engine.probe_answer(&shape, &engine.stat_workspace()),
            AnswerProbe::Miss(AnswerMiss::Blob),
            "blob eviction misses"
        );
    }

    /// #2596: the stat-guarded refresh picks up out-of-band disk deltas —
    /// a changed file re-reads, a quiet pass reloads nothing, a new file
    /// loads, a vanished file removes — against the discovery-seeded
    /// stamps.
    #[test]
    fn refresh_workspace_picks_up_disk_deltas() {
        let (root, mut engine) = facade_engine();
        std::fs::create_dir_all(root.join("lib")).expect("lib dir");
        std::fs::write(root.join("lib/main.dart"), "int main() => 1;\n").expect("seed");
        engine.discover_workspace().expect("discover");
        let report = engine
            .analyze(&[], &mut |_| {}, &CancellationToken::default())
            .expect("analyze");
        assert!(report.is_empty(), "the seeded tree is clean");

        // A quiet pass: nothing moved, nothing reloads.
        let quiet = engine.refresh_workspace(usize::MAX).expect("quiet refresh");
        assert_eq!(quiet, RefreshStats::default(), "stamps match, zero reads");

        // An out-of-band edit: exactly that file reloads and the next
        // analyze carries the error.
        std::fs::write(root.join("lib/main.dart"), "int main() => 1 oops;\n").expect("edit");
        let moved = engine.refresh_workspace(usize::MAX).expect("refresh");
        assert_eq!(moved.reloaded, 1, "only the edited file re-read");
        assert_eq!(moved.removed, 0);
        let report = engine
            .analyze(&[], &mut |_| {}, &CancellationToken::default())
            .expect("analyze");
        assert!(
            report.iter().any(|row| row.code.name == "expected_token"),
            "the edit surfaces: {report:?}"
        );

        // A new file loads; removing it reverts (and removing the edited
        // file's error path — the revert — reloads it too).
        std::fs::write(root.join("lib/extra.dart"), "int broken(\n").expect("add");
        let added = engine.refresh_workspace(usize::MAX).expect("refresh");
        assert_eq!(added.reloaded, 1, "the new file loads");
        std::fs::remove_file(root.join("lib/extra.dart")).expect("remove");
        std::fs::write(root.join("lib/main.dart"), "int main() => 1;\n").expect("revert");
        let reverted = engine.refresh_workspace(usize::MAX).expect("refresh");
        assert_eq!(reverted.removed, 1, "the vanished file removes");
        assert_eq!(reverted.reloaded, 1, "the reverted file re-reads");
        let report = engine
            .analyze(&[], &mut |_| {}, &CancellationToken::default())
            .expect("analyze");
        assert!(
            report.is_empty(),
            "the reverted tree is clean again: {report:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// #2596: the refresh walk admits new paths under the live-path
    /// ceiling — a new file past the cap skips (counted, no residency),
    /// and the next pass with room loads it; an already-loaded file
    /// reloads past the cap regardless (a re-read replaces, never grows).
    #[test]
    fn refresh_workspace_admits_new_paths_under_the_cap() {
        let (root, mut engine) = facade_engine();
        std::fs::create_dir_all(root.join("lib")).expect("lib dir");
        std::fs::write(root.join("lib/main.dart"), "int main() => 1;\n").expect("seed");
        engine.discover_workspace().expect("discover");
        let live = engine.file_table().len();
        assert!(live >= 1, "the seeded file is interned");

        // One slot of headroom: a second new file stays skipped while the
        // cap pins the table at `live`.
        std::fs::write(root.join("lib/extra.dart"), "int broken(\n").expect("add");
        let skipped = engine.refresh_workspace(live).expect("refresh");
        assert_eq!(skipped.skipped, 1, "the new path past the cap skips");
        assert_eq!(skipped.reloaded, 0);
        assert_eq!(engine.file_table().len(), live, "residency never grew");

        // Room appears (the cap lifts): the same pass shape loads it.
        let loaded = engine.refresh_workspace(live + 1).expect("refresh");
        assert_eq!(loaded.skipped, 0);
        assert_eq!(loaded.reloaded, 1, "the skipped path loads once admitted");
        let report = engine
            .analyze(&[], &mut |_| {}, &CancellationToken::default())
            .expect("analyze");
        assert!(
            report.iter().any(|row| row.code.name == "expected_token"),
            "the admitted file surfaces its error: {report:?}"
        );

        // A reload of an already-loaded file ignores the cap: content
        // replacement never grows residency.
        std::fs::write(root.join("lib/main.dart"), "int main() => 1 oops;\n").expect("edit");
        let moved = engine.refresh_workspace(live).expect("refresh");
        assert_eq!(moved.reloaded, 1, "a loaded path reloads past the cap");
        assert_eq!(moved.skipped, 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A throwaway pubspec-less tree + the synthetic SDK — the bare floor
    /// ([`PackageTable::basic`] over `None`), the shape `dart analyze
    /// <dir>` meets outside any package. The tree probes the walk's
    /// exclusions: `.dot.dart` (the dot rule covers root files) and
    /// `.hidden/c.dart` (a nested hidden directory) must stay undiscovered;
    /// `a.dart` and `sub/b.dart` are the accepted set.
    fn bare_floor_engine() -> (PathBuf, Engine) {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "dartq-engine-bare-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let write = |relative: &str, content: &str| {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, content).expect("file");
        };
        write("a.dart", "var a = 1;\n");
        write("sub/b.dart", "var b = 2;\n");
        write(".dot.dart", "var dot = 3;\n");
        write(".hidden/c.dart", "var hidden = 4;\n");
        write("sdk/version", "3.13.1\n");
        write(
            "sdk/lib/libraries.json",
            r#"{"vm": {"libraries": {"core": {"uri": "core/core.dart"}}}}"#,
        );
        write(
            "sdk/lib/_internal/allowed_experiments.json",
            r#"{"version": 1, "experimentSets": {"sdkExperiments": []}, "sdk": {"default": {"experimentSet": "sdkExperiments"}}, "packages": {}}"#,
        );
        // Canonicalize before discovery resolves it (the #287 spelling
        // universe — macOS /var vs /private/var).
        let root = root.canonicalize().expect("fixture root resolves");
        let engine = Engine::new(EngineConfig {
            store: memory_store(),
            sdk: SdkSnapshot::load(&root.join("sdk"), None).expect("synthetic SDK loads"),
            packages: PackageTable::basic(&root, None).expect("bare table"),
            pub_config: Arc::new(PackageConfig {
                packages: Vec::new(),
                generator: None,
                generator_version: None,
                additional_properties: std::collections::BTreeMap::new(),
            }),
            config_dir: root.join(".dart_tool"),
            context_roots: Vec::new(),
            semdiag: None,
            target: DEFAULT_TARGET.to_owned(),
            declared_variables: FxHashMap::default(),
            experiments: Vec::new(),
        })
        .expect("engine");
        (root, engine)
    }

    /// The bare floor's discovery face: with no package identity to
    /// enumerate, the context root is the analyzed directory itself and the
    /// walk accepts its `.dart` files — the oracle's `BasicWorkspace`
    /// context-root walk, the face `dart analyze <bare-dir>` runs.
    #[test]
    fn bare_floor_discovery_walks_the_target_tree() {
        let (root, mut engine) = bare_floor_engine();
        let stats = engine.discover_workspace().expect("walk");
        assert_eq!(stats.file_count, 2, "a.dart and sub/b.dart accepted");
        for name in ["a.dart", "sub/b.dart"] {
            assert!(
                engine.file_table().try_file_id(&root.join(name)).is_some(),
                "{name} discovered"
            );
        }
    }

    /// The bare floor's walk keeps the oracle's built-in exclusions: the
    /// dot rule covers files and directories alike, at the root and nested.
    #[test]
    fn bare_floor_discovery_excludes_dot_names() {
        let (root, mut engine) = bare_floor_engine();
        engine.discover_workspace().expect("walk");
        for name in [".dot.dart", ".hidden/c.dart"] {
            assert!(
                engine.file_table().try_file_id(&root.join(name)).is_none(),
                "{name} excluded"
            );
        }
    }

    /// The ingest's stale policy: a fresh generation REPLACES the staged
    /// one (superseded payloads leave at the refresh instead of piling
    /// under a long-lived daemon — the audit's F-B), and a snapshot larger
    /// than [`WARM_START_STAGING_CAP`] stages its head deterministically.
    #[test]
    fn ingest_replaces_the_staged_generation_and_caps_the_snapshot() {
        let (root, mut engine) = facade_engine();
        let file = engine.set_content(&root.join("lib/a.dart"), b"int a() => 1;\n");
        engine.apply_pending(&mut |_| {});
        let payload = PersistedFacts::of(
            &engine.state.residency[&file],
            &engine.state.strings,
            &engine.state.files,
        );
        let key = |hash: u8| EntryKey {
            content_hash: [hash; 16],
            feature_fingerprint: 0,
            semantic_version: 0,
        };
        // Generation 1, staged directly (the ingest's product face).
        engine.state.warm_start.insert(key(1), payload.clone());
        engine.state.warm_start.insert(key(2), payload.clone());

        // Generation 2 carries one fresh key: the superseded generation-1
        // keys leave at the refresh.
        let snapshot = Snapshot {
            header: GenerationHeader {
                format_version: SNAPSHOT_FORMAT_VERSION,
                semantic_version: 0,
                sdk_identity: String::new(),
                package_graph_fingerprint: [0; 16],
                context_salt: [0; 16],
            },
            tables: RemapTables::default(),
            entries: vec![Entry {
                key: key(3),
                payload: payload.clone(),
            }],
        };
        assert_eq!(
            engine.ingest_facts_snapshot(snapshot),
            1,
            "the fresh generation staged its one entry"
        );
        assert!(engine.state.warm_start.contains_key(&key(3)));
        assert!(
            !engine.state.warm_start.contains_key(&key(1))
                && !engine.state.warm_start.contains_key(&key(2)),
            "the superseded generation left at the refresh"
        );

        // The cap: a snapshot one entry past it stages exactly the cap, and
        // the head entries win (deterministic pick; a missing tail entry is
        // an accelerator miss, never an output change).
        let entries: Vec<Entry<PersistedFacts>> = (0..=WARM_START_STAGING_CAP)
            .map(|i| {
                let mut hash = [0u8; 16];
                hash[..8].copy_from_slice(&(i as u64).to_le_bytes());
                Entry {
                    key: EntryKey {
                        content_hash: hash,
                        feature_fingerprint: 0,
                        semantic_version: 0,
                    },
                    payload: payload.clone(),
                }
            })
            .collect();
        let snapshot = Snapshot {
            header: GenerationHeader {
                format_version: SNAPSHOT_FORMAT_VERSION,
                semantic_version: 0,
                sdk_identity: String::new(),
                package_graph_fingerprint: [0; 16],
                context_salt: [0; 16],
            },
            tables: RemapTables::default(),
            entries,
        };
        assert_eq!(
            engine.ingest_facts_snapshot(snapshot),
            WARM_START_STAGING_CAP,
            "the cap staged the snapshot's head, one entry short of the input"
        );
    }

    /// The public settled-face accessor (#722 seam) through the facade: a
    /// `set_content`-interned but not-yet-applied file answers `None` (not
    /// resident — the caller-fallback signal); after `apply_pending` the
    /// same id answers the persisted face, the package-baseline feature set
    /// for this fixture. Mirrors `l1`'s accessor test through the public
    /// method instead of the internal state.
    #[test]
    fn settled_features_projects_the_persisted_face() {
        let (root, mut engine) = facade_engine();
        let file = engine.set_content(&root.join("lib/a.dart"), b"void f() {}\n");
        assert!(
            engine.settled_features(file).is_none(),
            "interned but not resident: nothing settled yet"
        );
        engine.apply_pending(&mut |_| {});
        let features = engine
            .settled_features(file)
            .expect("a resident file has a persisted face");
        assert!(
            features.is_enabled(Feature::Patterns),
            "the unpinned 3.5 package keeps the baseline posture"
        );
    }

    /// The memory decomposition (#2210) after a cold discover + analyze:
    /// every family row is present once, the residency/store faces count
    /// what the run admitted, and the counters move with the workspace.
    #[test]
    fn memory_report_counts_the_admitted_workspace() {
        let (root, mut engine) = facade_engine();
        std::fs::create_dir_all(root.join("lib")).expect("lib dir");
        std::fs::write(
            root.join("lib/a.dart"),
            "import 'b.dart';\nvoid a() { b(); }\n",
        )
        .expect("a");
        std::fs::write(root.join("lib/b.dart"), "void b() {}\n").expect("b");
        let stats = engine.discover_workspace().expect("discover");
        assert!(stats.file_count >= 2);
        engine
            .analyze(&[], &mut |_| {}, &CancellationToken::default())
            .expect("analyze");
        let report = engine.memory_report();
        let row = |family: &str| {
            let rows: Vec<_> = report
                .iter()
                .filter(|(name, _, _)| *name == family)
                .collect();
            assert_eq!(rows.len(), 1, "{family} reported once");
            rows[0].1
        };
        assert_eq!(row("residency_files"), engine.state.residency.len() as u64);
        assert!(row("residency_files") >= 2);
        assert_eq!(row("store_bytes"), engine.stored_bytes());
        assert!(row("residency_line_index") > 0);
        assert!(
            row("index_captures") > 0,
            "every resident file carries a capture"
        );
        assert!(
            row("index_library_surfaces") > 0,
            "the analyze built surfaces"
        );
        assert_eq!(
            row("index_postings"),
            engine.postings_bytes(),
            "the postings row is the public counter"
        );
        assert!(
            report
                .iter()
                .all(|(_, _, kind)| matches!(*kind, "exact" | "est" | "count"))
        );
    }

    /// The memory-status face over an armed budget: the limit reads back,
    /// a real run's boundary polls leave a sample (unix), and a
    /// no-pressure run stays at tier 0 with no tier key. The unbudgeted
    /// engine answers the default — nothing armed, nothing sampled,
    /// nothing degraded.
    #[test]
    fn memory_status_reports_the_armed_budget() {
        let (root, mut engine) = facade_engine();
        std::fs::create_dir_all(root.join("lib")).expect("lib dir");
        std::fs::write(root.join("lib/a.dart"), "void a() {}\n").expect("a");
        // 1 TiB: armed, but no realistic test RSS crosses it — the
        // posture stays at tier 0 deterministically.
        engine.set_memory_limit(Some(1024 * 1024));
        engine.discover_workspace().expect("discover");
        engine
            .analyze(&[], &mut |_| {}, &CancellationToken::default())
            .expect("analyze");
        let status = engine.memory_status();
        assert_eq!(status.limit_mib, Some(1024 * 1024));
        assert_eq!(
            status.degraded_tiers, 0,
            "no pressure under the 1 TiB limit"
        );
        assert_eq!(status.degraded_tier, None);
        #[cfg(unix)]
        assert!(
            status.rss_bytes.is_some(),
            "a polled boundary left a sample"
        );

        let (_, engine) = facade_engine();
        assert_eq!(
            engine.memory_status(),
            MemoryStatus::default(),
            "unbudgeted: the sampler never ran"
        );
    }

    /// Discovery over several package roots enqueues exactly the per-root
    /// sorted order concatenated in sorted root order — the order the
    /// serial per-root loop produced before the roots fanned out.
    #[test]
    fn discovery_enqueues_roots_in_sorted_order() {
        let (root, mut engine) = facade_engine();
        for relative in [
            "lib/z.dart",
            "lib/a.dart",
            "test/m_test.dart",
            "tool/t.dart",
        ] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(&path, "void f() {}\n").expect("file");
        }
        engine.discover_workspace().expect("discover");
        let order: Vec<PathBuf> = engine
            .state
            .pending_order
            .iter()
            .filter_map(|file| engine.state.files.path(*file).map(Path::to_path_buf))
            .filter(|path| path.extension().is_some_and(|ext| ext == "dart"))
            .collect();
        let mut sorted = order.clone();
        sorted.sort();
        assert_eq!(
            order, sorted,
            "one root: the enqueue order is the sorted walk"
        );
        assert_eq!(order.len(), 4);
    }

    /// The residency-epoch gate on the nested-pubspec scan (#1527): a
    /// turn without residency growth runs no scan pass at all — the warm
    /// daemon keystroke pays O(1) here — while a growth turn reopens the
    /// gate exactly once and still mounts the nested boundary (the memo's
    /// first-stat-per-directory contract holds across the gate). The
    /// `nested_scan_passes` instrumentation counts actual passes.
    #[test]
    fn warm_turns_skip_the_nested_pubspec_scan() {
        let (root, mut engine) = facade_engine();
        let nested_dir = root.join("packages/sub");
        std::fs::create_dir_all(nested_dir.join("lib")).expect("nested dirs");
        std::fs::write(
            nested_dir.join("pubspec.yaml"),
            "name: sub\nversion: 0.1.0\n",
        )
        .expect("nested pubspec");
        // Two files share the fresh directory: the first pass queues and
        // walks it once (the to_scan dedup face).
        engine.set_content(&nested_dir.join("lib/a.dart"), b"void a() {}\n");
        engine.set_content(&nested_dir.join("lib/b.dart"), b"void b() {}\n");
        engine.apply_pending(&mut |_| {});
        assert!(engine.state.residency_epoch > engine.nested_scan_epoch);
        engine.capture_nested_pubspecs();
        assert_eq!(engine.nested_scan_passes, 1);
        assert_eq!(engine.nested_scan_epoch, engine.state.residency_epoch);
        assert!(
            engine
                .captured_pubspecs()
                .contains(&nested_dir.join("pubspec.yaml")),
            "the growth pass mounts the nested boundary"
        );
        let memo = engine.pubspec_dirs_scanned.clone();
        // Warm turn: no residency growth — the whole pass is skipped.
        engine.capture_nested_pubspecs();
        assert_eq!(engine.nested_scan_passes, 1, "warm turn scans nothing");
        assert_eq!(engine.pubspec_dirs_scanned, memo);
        // The next residency growth reopens the gate exactly once.
        engine.set_content(&root.join("lib/c.dart"), b"void c() {}\n");
        engine.apply_pending(&mut |_| {});
        assert!(engine.state.residency_epoch > engine.nested_scan_epoch);
        engine.capture_nested_pubspecs();
        assert_eq!(engine.nested_scan_passes, 2);
    }

    /// The validator face's mount (#2773): a bad pubspec (the
    /// `missing_name` shape) analyzed through the real pipeline emits the
    /// validator's row exactly once, attributed to the pubspec file
    /// itself — the commands-side pubspec pass carries no family rows
    /// anymore, so this face is the row's only source.
    #[test]
    fn pubspec_validator_row_flows_through_analyze_once() {
        let (root, mut engine) = facade_engine();
        std::fs::write(root.join("pubspec.yaml"), "environment:\n  sdk: ^3.5.0\n")
            .expect("pubspec");
        engine.set_content(&root.join("lib/a.dart"), b"void a() {}\n");
        let cancel = CancellationToken::new();
        let events = &mut |_: EngineEvent| {};
        let rows = engine.analyze(&[], events, &cancel).expect("analyze");
        assert_eq!(rows.len(), 1, "exactly one validator row: {rows:?}");
        assert_eq!(rows[0].code.name, "missing_name");
        assert_eq!(
            engine.state.files.path(rows[0].file),
            Some(root.join("pubspec.yaml").as_path()),
        );
    }

    /// The manifest face's gate (#2773): the captured
    /// `android/AndroidManifest.xml` validates only when the governing
    /// options enable `chrome-os-manifest-checks` — off by default (the
    /// oracle's field default, `analysis_options.dart` :54), on for a
    /// root entry carrying it, the `no_touchscreen_feature` row emitting
    /// exactly once when enabled.
    #[test]
    fn manifest_validator_rows_honor_the_gate() {
        let (root, mut engine) = facade_engine();
        std::fs::create_dir_all(root.join("android")).expect("android dir");
        std::fs::write(
            root.join("android/AndroidManifest.xml"),
            "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n</manifest>\n",
        )
        .expect("manifest");
        engine.set_content(&root.join("lib/a.dart"), b"void a() {}\n");
        let cancel = CancellationToken::new();
        let events = &mut |_: EngineEvent| {};
        let off = engine.analyze(&[], events, &cancel).expect("gate off");
        assert!(
            off.iter()
                .all(|row| row.code.name != "no_touchscreen_feature"),
            "default is off: {off:?}"
        );
        let mut options = analysis_options::AnalysisOptions::default();
        options.chrome_os_manifest_checks = Some(true);
        engine.state.options.insert(root.clone(), Arc::new(options));
        let on = engine.analyze(&[], events, &cancel).expect("gate on");
        assert_eq!(
            on.iter()
                .filter(|row| row.code.name == "no_touchscreen_feature")
                .count(),
            1,
            "exactly one manifest row: {on:?}"
        );
    }

    /// The shared-output face (#1387), end to end through the facade: the
    /// rows are byte-identical to the owned face on every path, and a
    /// zero-dirty cycle hands back the same standing allocation — one
    /// refcount, no row clones (`Arc::ptr_eq`). After an edit the rebuild
    /// runs under both the splice arm (the previous share dropped first, so
    /// the old rows move) and its full-merge fallback (a share still held),
    /// and the shared face stays row-equal to the owned face across both.
    /// The spliced rebuild pins against a fresh engine's cold analyze — a
    /// wholesale merge from scratch, not a re-serve of the standing cache,
    /// which would green-light a truncated splice against its own
    /// truncation.
    #[test]
    fn shared_analyze_matches_the_owned_face_and_shares_the_standing_rows() {
        let (root, mut engine) = facade_engine();
        let lib = root.join("lib");
        // Each file carries its own `dart:math` miss: the synthetic SDK
        // registers only `core`, so the import does not resolve — one
        // `uri_does_not_exist` row per file, so the sharing has rows to save.
        engine.set_content(
            &lib.join("a.dart"),
            b"import 'dart:math' show zork;\nint a() => 1;\n",
        );
        engine.set_content(
            &lib.join("b.dart"),
            b"import 'dart:math' show werm;\nint b() => 2;\n",
        );
        let cancel = CancellationToken::new();
        let events = &mut |_: EngineEvent| {};

        let owned = engine.analyze(&[], events, &cancel).expect("cold");
        assert_eq!(
            owned.len(),
            2,
            "one uri_does_not_exist row per file (the synthetic SDK \
             registers only core, so dart:math misses): {owned:?}"
        );

        // Zero-dirty cycles: the shared face serves the standing buffer.
        let first = engine.analyze_shared(&[], events, &cancel).expect("shared");
        let second = engine
            .analyze_shared(&[], events, &cancel)
            .expect("shared again");
        assert_eq!(first.as_ref(), &owned, "shared rows equal the owned face");
        assert_eq!(second.as_ref(), &owned);
        assert!(
            Arc::ptr_eq(&first, &second),
            "the standing buffer is shared, not re-cloned"
        );
        // The owned face over the same state agrees row-for-row: the shared
        // face's identity path changed nothing observable.
        assert_eq!(engine.analyze(&[], events, &cancel).expect("owned"), *first);

        // An edit rebuilds the merge. With the previous shares still held,
        // the splice cannot move the old rows and falls back to the full
        // merge — the degrade-to-clone arm — and the shared face stays
        // byte-equal to the owned face.
        engine.set_content(
            &lib.join("a.dart"),
            b"import 'dart:math' show zork;\nint a() => 1;\nint extra() => 3;\n",
        );
        let edited_shared = engine
            .analyze_shared(&[], events, &cancel)
            .expect("edited shared");
        let edited_owned = engine.analyze(&[], events, &cancel).expect("edited owned");
        assert_eq!(edited_shared.as_ref(), &edited_owned);
        // Dropping the held shares lets the next rebuild splice. The oracle
        // is a fresh engine's cold analyze of the same final state: a
        // wholesale merge from scratch, with no standing cache to share the
        // splice's failure modes (a re-analyze here would be served from
        // the standing buffer — truncation against truncation).
        drop(first);
        drop(second);
        drop(edited_shared);
        engine.set_content(
            &lib.join("b.dart"),
            b"import 'dart:math' show werm;\nint b() => 2;\nint more() => 4;\n",
        );
        let spliced_shared = engine
            .analyze_shared(&[], events, &cancel)
            .expect("spliced shared");
        let (fresh_root, mut fresh_engine) = facade_engine();
        fresh_engine.set_content(
            &fresh_root.join("lib/a.dart"),
            b"import 'dart:math' show zork;\nint a() => 1;\nint extra() => 3;\n",
        );
        let fresh_b = fresh_engine.set_content(
            &fresh_root.join("lib/b.dart"),
            b"import 'dart:math' show werm;\nint b() => 2;\nint more() => 4;\n",
        );
        let cold = fresh_engine
            .analyze(&[], events, &cancel)
            .expect("oracle cold analyze");
        assert_eq!(
            spliced_shared.as_ref(),
            &cold,
            "the spliced rebuild matches a from-scratch full merge"
        );
        // The re-analyzed contributor's presence pins from the oracle's own
        // rows: b.dart sorts last, so its fresh row — its own `dart:math`
        // miss (the synthetic SDK registers only core, and an unresolved
        // target skips the shown-name check, so no `werm` row exists) — is
        // exactly the tail the weave's exit edge must drain.
        let tail = cold.last().expect("the oracle holds both misses");
        assert_eq!(
            tail.file, fresh_b,
            "the trailing contributor's fresh row is the drained tail: {cold:?}"
        );
    }

    /// The fingerprint-keyed reuse gate (g485 W2), end to end: an API-face
    /// edit that lands *without* an analyze carries its closure forward as
    /// invalidated, and the undo restores every face the closure was
    /// about to serve — so the gated analyze recomputes only the edited
    /// library (its record dropped with its identity move) and keeps the
    /// importer's recorded run (its cycle fingerprint returned). A face
    /// that stays moved recomputes its whole downstream instead: the gate
    /// never fires, the trace stays silent.
    #[test]
    fn undo_restores_the_recorded_run_through_the_fingerprint_gate() {
        let (root, mut engine) = facade_engine();
        let lib = root.join("lib");
        let a_src = "int a() => 1;\n";
        let a_moved = "int a() => 1;\nint extra() => 2;\n";
        let b_src = "import 'a.dart';\nint b() => a();\n";
        let events = &mut |_: EngineEvent| {};
        let cancel = CancellationToken::new();

        engine.set_content(&lib.join("a.dart"), a_src.as_bytes());
        engine.set_content(&lib.join("b.dart"), b_src.as_bytes());
        let baseline = engine
            .analyze(&[], &mut |_: EngineEvent| {}, &cancel)
            .expect("cold");
        assert!(baseline.is_empty(), "the fixture analyzes clean");

        // The face move lands as bare applies (no analyze): the closure
        // carries forward, the edited library's record drops with its
        // identity, the importer's record survives untouched.
        engine.set_content(&lib.join("a.dart"), a_moved.as_bytes());
        engine.apply_pending(&mut |_: EngineEvent| {});
        engine.set_content(&lib.join("a.dart"), a_src.as_bytes());
        engine.apply_pending(events);

        // The gated analyze: one recompute (the edited library), one reuse.
        let trace =
            std::env::temp_dir().join(format!("dartq-engine-w2-undo-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&trace);
        engine.set_trace_sink(Some(event::TraceSink::create(&trace).expect("sink opens")));
        let undone = engine.analyze(&[], events, &cancel).expect("undo analyze");
        engine.set_trace_sink(None);
        assert_eq!(undone, baseline, "the undo serves the recorded runs");
        drop(engine);
        let capture = std::fs::read_to_string(&trace).expect("capture readable");
        assert_eq!(
            capture
                .lines()
                .filter(|line| line.contains("\"event\":\"CycleReused\""))
                .count(),
            1,
            "the standing fingerprint fired once: {capture}"
        );
        assert!(
            capture.contains("\"event\":\"CycleReused\",\"libraries\":1"),
            "exactly the importer's run stood: {capture}"
        );
        assert_eq!(
            capture
                .lines()
                .filter(|line| line.contains("\"event\":\"LibraryAnalyzed\""))
                .filter(|line| line.contains("\"from_cache\":false"))
                .count(),
            1,
            "only the edited library recomputed: {capture}"
        );

        // The negative control: a face that stays moved flips the whole
        // downstream — the importer's recorded digest no longer matches, so
        // both libraries recompute and no reuse row fires.
        let mut engine = facade_engine().1;
        engine.set_content(&lib.join("a.dart"), a_src.as_bytes());
        engine.set_content(&lib.join("b.dart"), b_src.as_bytes());
        engine
            .analyze(&[], &mut |_: EngineEvent| {}, &cancel)
            .expect("cold");
        engine.set_content(&lib.join("a.dart"), a_moved.as_bytes());
        engine.apply_pending(events);
        let trace2 = trace.with_extension("moved.jsonl");
        engine.set_trace_sink(Some(event::TraceSink::create(&trace2).expect("sink opens")));
        engine.analyze(&[], events, &cancel).expect("moved analyze");
        engine.set_trace_sink(None);
        drop(engine);
        let capture2 = std::fs::read_to_string(&trace2).expect("capture readable");
        assert!(
            !capture2.contains("\"event\":\"CycleReused\""),
            "a moved dependency face never reuses: {capture2}"
        );
        assert_eq!(
            capture2
                .lines()
                .filter(|line| line.contains("\"event\":\"LibraryAnalyzed\""))
                .filter(|line| line.contains("\"from_cache\":false"))
                .count(),
            2,
            "the face move recomputed the whole downstream: {capture2}"
        );
        let _ = std::fs::remove_file(&trace);
        let _ = std::fs::remove_file(&trace2);
    }

    /// The multi-apply clobber pin (#1567): a dependency's signature face
    /// move that lands as an out-of-analyze apply, followed by a second
    /// body-only apply before the next analyze, must survive the wait — the
    /// dirty flag means "any signature-bearing face moved since the last
    /// analyze", so applies accumulate and a body-only batch cannot retire
    /// an earlier apply's move. Under the overwrite, the gated analyze
    /// skipped the condensation rebuild and the reuse gate served the
    /// cascade-invalidated importer's pre-move recorded run. Pinned against
    /// a fresh cold engine over the same final contents: the stale serve
    /// would hand back the importer's clean run while the oracle reports the
    /// moved signature's broken shown name.
    #[test]
    fn body_only_apply_between_face_moves_keeps_the_cascade_recompute() {
        let (root, mut engine) = facade_engine();
        let lib = root.join("lib");
        // The face move renames the dependency's declaration while the
        // importer pins its shown name to the old one — so the move
        // genuinely moves the importer's rows (`undefined_shown_name`: the
        // rename drops `dep` from the export scope). A return-type edit
        // would not: the engine reports no row for it, and both the gated
        // and the oracle run would stay empty, pinning nothing.
        let dep_stable = "int dep() => 1;\n";
        let dep_moved = "int dep2() => 1;\n";
        let dep_body = "int dep2() => 11;\n";
        let importer = "import 'dep.dart' show dep;\nint use() => dep();\n";
        let events = &mut |_: EngineEvent| {};
        let cancel = CancellationToken::new();

        engine.set_content(&lib.join("dep.dart"), dep_stable.as_bytes());
        let use_id = engine.set_content(&lib.join("use.dart"), importer.as_bytes());
        let baseline = engine
            .analyze(&[], &mut |_: EngineEvent| {}, &cancel)
            .expect("cold");
        assert!(baseline.is_empty(), "the stable fixture analyzes clean");

        // Apply A: the dependency's declaration face moves (the rename) —
        // the importer cascade-invalidates with
        // its recorded run retained. Apply B: a body-only literal edit.
        engine.set_content(&lib.join("dep.dart"), dep_moved.as_bytes());
        engine.apply_pending(events);
        assert!(
            engine.state.structure_dirty,
            "the face move marks the structure dirty"
        );
        engine.set_content(&lib.join("dep.dart"), dep_body.as_bytes());
        engine.apply_pending(events);
        assert!(
            engine.state.structure_dirty,
            "the body-only apply must not retire the pending face move"
        );

        let warm = engine.analyze(&[], events, &cancel).expect("gated analyze");

        // The oracle: a fresh cold engine over the same final contents, same
        // interning order.
        let (fresh_root, mut fresh) = facade_engine();
        fresh.set_content(&fresh_root.join("lib/dep.dart"), dep_body.as_bytes());
        fresh.set_content(&fresh_root.join("lib/use.dart"), importer.as_bytes());
        let cold = fresh
            .analyze(&[], &mut |_: EngineEvent| {}, &cancel)
            .expect("oracle cold analyze");
        assert!(
            cold.iter().any(|row| row.file == use_id),
            "the moved signature must genuinely move the importer's \
             diagnostics, or this pin proves nothing: {cold:?}"
        );
        // The rows' messages embed each engine's own fixture root: the
        // shown-name warning renders the resolved target's absolute URI
        // (`directive_library_uri`), and warm/cold run over different temp
        // dirs. The comparison projects every field verbatim except that
        // one root prefix, normalized to a placeholder.
        let visible = |rows: &[Diagnostic], root: &Path| -> Vec<_> {
            let uri = format!("file://{}", root.display());
            rows.iter()
                .map(|row| {
                    (
                        row.severity,
                        row.code.name,
                        row.message.replace(uri.as_str(), "<fixture>"),
                        row.file,
                        (row.range.offset, row.range.length),
                        row.correction.clone(),
                    )
                })
                .collect()
        };
        assert_eq!(
            visible(&warm, &root),
            visible(&cold, &fresh_root),
            "the gated analyze recomputes the cascade"
        );
    }

    /// The options-rows face's local determinism (#1851): rows emit in
    /// options-file path order, one row set per distinct loaded path.
    /// Entries sharing a path collapse even when their loads don't share an
    /// Arc, and the winner between distinct loads of one path is the
    /// lowest governing root (a unique map key) — never hash iteration
    /// order.
    #[test]
    fn option_rows_emit_path_sorted_with_path_keyed_dedup() {
        let (root, mut engine) = facade_engine();
        let empty = |root: &Path| {
            PackageConfig::parse(r#"{"configVersion": 2, "packages": []}"#)
                .map(|config| (config, root.to_path_buf()))
                .expect("empty config")
        };
        // One options file loaded twice with different contents: same
        // file_path, distinct Arcs — the tie-break face the shared-Arc
        // alias cannot distinguish. The rewrite swaps the broken include
        // target, so the two loads carry different row messages.
        std::fs::write(
            root.join("analysis_options.yaml"),
            "include: missing.yaml\n",
        )
        .expect("options");
        let (config, config_dir) = empty(&root);
        let first = Arc::new(analysis_options::AnalysisOptions::load(
            &root.join("analysis_options.yaml"),
            &config,
            &config_dir,
        ));
        std::fs::write(
            root.join("analysis_options.yaml"),
            "include: replaced.yaml\n",
        )
        .expect("options");
        let (config, config_dir) = empty(&root);
        let second = Arc::new(analysis_options::AnalysisOptions::load(
            &root.join("analysis_options.yaml"),
            &config,
            &config_dir,
        ));
        // A second distinct path, sorting after the root file's.
        std::fs::create_dir_all(root.join("lib")).expect("lib dir");
        std::fs::write(
            root.join("lib/analysis_options.yaml"),
            "include: also_missing.yaml\n",
        )
        .expect("nested options");
        let (config, config_dir) = empty(&root);
        let nested = Arc::new(analysis_options::AnalysisOptions::load(
            &root.join("lib/analysis_options.yaml"),
            &config,
            &config_dir,
        ));
        assert!(
            !first.issues.is_empty() && !second.issues.is_empty() && !nested.issues.is_empty(),
            "the broken includes must record real rows"
        );

        // Three governing entries: two keys aliasing one path (distinct
        // loads — `root` sorts before `zkey`), one carrying the nested
        // path. The assembled map's synthesized default at `root` is
        // replaced.
        engine.state.options.insert(root.clone(), first);
        engine.state.options.insert(root.join("zkey"), second);
        engine.state.options.insert(root.join("lib"), nested);

        let rows = engine.option_issue_rows();
        assert_eq!(
            rows.len(),
            2,
            "aliased paths collapse to one row set each: {rows:?}"
        );
        // Path-sorted emission: the root file's row set before the lib
        // file's, whatever the map's iteration order was.
        let paths: Vec<_> = rows
            .iter()
            .map(|row| engine.state.files.path(row.file).expect("interned"))
            .collect();
        assert!(paths[0] < paths[1], "rows emit path-sorted: {paths:?}");
        // The dedup winner at the aliased path is the lowest governing
        // root's load — the `missing.yaml` spelling, not the `zkey`
        // entry's `replaced.yaml` rewrite.
        assert!(
            rows[0].message.contains("'missing.yaml'") && !rows[0].message.contains("replaced"),
            "the lowest governing root's load wins the aliased path: {:?}",
            rows[0].message
        );
        assert!(
            rows[1].message.contains("'also_missing.yaml'"),
            "the second path's row set follows: {:?}",
            rows[1].message
        );
    }

    /// The options-file rows' YAML ignore face: the file's own
    /// `# ignore:` citation on a row's line — or a file-wide
    /// `# ignore_for_file:` — drops the row before it joins the output,
    /// while a wrong-code citation suppresses nothing (the
    /// `IgnoreInfo.forYaml` filter, upstream Dart SDK source,
    /// `pkg/analyzer/lib/src/pubspec/pubspec_validator.dart` :80-83).
    #[test]
    fn option_rows_honor_yaml_ignore_comments() {
        let (root, mut engine) = facade_engine();
        let empty = |root: &Path| {
            PackageConfig::parse(r#"{"configVersion": 2, "packages": []}"#)
                .map(|config| (config, root.to_path_buf()))
                .expect("empty config")
        };
        let rows_for = |engine: &mut Engine, text: &str| {
            std::fs::write(root.join("analysis_options.yaml"), text).expect("options");
            let (config, config_dir) = empty(&root);
            let options = Arc::new(analysis_options::AnalysisOptions::load(
                &root.join("analysis_options.yaml"),
                &config,
                &config_dir,
            ));
            assert!(
                !options.issues.is_empty(),
                "the broken include must record a real row: {text:?}"
            );
            engine.state.options.insert(root.clone(), options);
            engine.option_issue_rows()
        };

        // The baseline: the missing include reports.
        assert_eq!(rows_for(&mut engine, "include: missing.yaml\n").len(), 1);
        // A wrong-code citation is not a citation.
        assert_eq!(
            rows_for(
                &mut engine,
                "include: missing.yaml # ignore: some_other_code\n"
            )
            .len(),
            1
        );
        // The row's own line carries the citation: suppressed.
        assert!(
            rows_for(
                &mut engine,
                "include: missing.yaml # ignore: include_file_not_found\n"
            )
            .is_empty()
        );
        // The citation alone on its line targets the row's line below.
        assert!(
            rows_for(
                &mut engine,
                "# ignore: include_file_not_found\ninclude: missing.yaml\n"
            )
            .is_empty()
        );
        // The file-wide citation suppresses wherever the row lands.
        assert!(
            rows_for(
                &mut engine,
                "# ignore_for_file: include_file_not_found\ninclude: missing.yaml\n"
            )
            .is_empty()
        );
    }

    /// The Dart-file ignore table's matching rules, mirrored from
    /// `IgnoreInfo` (upstream Dart SDK source,
    /// `pkg/analyzer/lib/src/ignore_comments/ignore_info.dart`): head
    /// forms, line scope, `type=` families, plugin-qualified citations, and
    /// the string/block-comment bounds of a citation.
    #[test]
    fn dart_ignores_mirror_the_upstream_matching_rules() {
        const WARN: DiagnosticType = DiagnosticType::StaticWarning;
        const NAME: &str = "text_direction_code_point_in_comment";
        let suppresses = |text: &str, line: u32, name: &str, dtype: DiagnosticType| {
            DartIgnores::parse(text).ignored(line, name, dtype)
        };

        // Same-line scope: the citation on the row's line only.
        assert!(suppresses(
            "void f() {} // ignore: text_direction_code_point_in_comment\n",
            1,
            NAME,
            WARN
        ));
        assert!(!suppresses(
            "void f() {} // ignore: text_direction_code_point_in_comment\nvoid g() {}\n",
            2,
            NAME,
            WARN
        ));
        // Alone on its line: the NEXT line (:123-133).
        assert!(suppresses(
            "// ignore: text_direction_code_point_in_comment\nvoid f() {}\n",
            2,
            NAME,
            WARN
        ));
        assert!(!suppresses(
            "// ignore: text_direction_code_point_in_comment\nvoid f() {}\n",
            1,
            NAME,
            WARN
        ));
        // The line head tolerates the `///` extra-slash run (:226-229).
        assert!(suppresses(
            "/// ignore: text_direction_code_point_in_comment\nvoid f() {}\n",
            2,
            NAME,
            WARN
        ));
        // The for-file head tolerates no extra slashes (:259-263), and
        // suppresses file-wide once recognized.
        let slashed = "/// ignore_for_file: text_direction_code_point_in_comment\nvoid f() {}\n";
        assert!(!suppresses(slashed, 1, NAME, WARN) && !suppresses(slashed, 2, NAME, WARN));
        assert!(suppresses(
            "// ignore_for_file: text_direction_code_point_in_comment\nvoid f() {}\n",
            2,
            NAME,
            WARN
        ));
        // A wrong code is not a citation.
        assert!(!suppresses(
            "// ignore: dead_code\nvoid f() {}\n",
            2,
            NAME,
            WARN
        ));
        // The `type=` family form matches its family only (:67-76).
        assert!(suppresses(
            "// ignore: type=warning\nvoid f() {}\n",
            2,
            "any_code",
            WARN
        ));
        assert!(!suppresses(
            "// ignore: type=warning\nvoid f() {}\n",
            2,
            "any_code",
            DiagnosticType::Lint
        ));
        // A plugin-qualified citation never matches a non-plugin row (:40-42).
        assert!(!suppresses(
            "// ignore: some_plugin/text_direction_code_point_in_comment\nvoid f() {}\n",
            2,
            NAME,
            WARN
        ));
        // A `uniqueName` spelling resolves through the registry aliases
        // (:44-51).
        assert!(suppresses(
            "// ignore: unnecessary_type_check_false\nvoid f() {}\n",
            2,
            "unnecessary_type_check",
            WARN
        ));
        // Citations exist only in real line comments: an `ignore:` spelling
        // inside a literal, a raw literal, or a block comment never cites.
        let literal = "var s = '// ignore: text_direction_code_point_in_comment';\nvoid f() {}\n";
        assert!(!suppresses(literal, 1, NAME, WARN) && !suppresses(literal, 2, NAME, WARN));
        let raw = "var s = r'// ignore: text_direction_code_point_in_comment';\nvoid f() {}\n";
        assert!(!suppresses(raw, 2, NAME, WARN));
        let block = "/* // ignore: text_direction_code_point_in_comment */\nvoid f() {}\n";
        assert!(!suppresses(block, 1, NAME, WARN) && !suppresses(block, 2, NAME, WARN));
        // An interpolation hole holds code again (its literal's contents
        // never cite), and the outer literal resumes after the hole — the
        // trailing comment on the resumed code line does cite.
        let interp =
            "var s = 'a ${'// ignore: x'} b'; // ignore: text_direction_code_point_in_comment\n";
        assert!(
            !suppresses(
                "var s = 'a ${'// ignore: text_direction_code_point_in_comment'} b';\nvoid f() {}\n",
                1,
                NAME,
                WARN
            ) && !suppresses(
                "var s = 'a ${'// ignore: text_direction_code_point_in_comment'} b';\nvoid f() {}\n",
                2,
                NAME,
                WARN
            )
        );
        assert!(suppresses(interp, 1, NAME, WARN));
    }

    /// A throwaway three-package workspace: the root `t`, an in-tree nested
    /// package `nested` (a path package beneath the workspace bound), and an
    /// out-of-tree path package `external` (a sibling directory, the
    /// fvm/flutter and pub-cache shape) — the fixture the closure-width
    /// posts pin. Returns `(workspace_root, external_root, engine)`.
    fn bounded_workspace_engine() -> (PathBuf, PathBuf, Engine) {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let parent = std::env::temp_dir().join(format!(
            "dartq-engine-bounded-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&parent);
        let write = |base: &Path, relative: &str, content: &str| {
            let path = base.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, content).expect("file");
        };
        let root = parent.join("ws");
        let external = parent.join("external");
        write(
            &root,
            "pubspec.yaml",
            "name: t\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\n",
        );
        write(
            &root,
            "pubspec.lock",
            "packages: {}\nsdks:\n  dart: \">=3.5.0 <4.0.0\"\n",
        );
        write(
            &root,
            ".dart_tool/package_config.json",
            r#"{"configVersion": 2, "packages": [
                {"name": "t", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"},
                {"name": "nested", "rootUri": "../pkg/nested", "packageUri": "lib/", "languageVersion": "3.5"},
                {"name": "external", "rootUri": "../../external", "packageUri": "lib/", "languageVersion": "3.5"}
            ], "generator": "pub"}"#,
        );
        write(
            &root,
            "lib/a.dart",
            "import 'package:external/e.dart';\nimport 'package:nested/n.dart';\n\nclass A extends E {}\n",
        );
        write(&root, "pkg/nested/pubspec.yaml", "name: nested\n");
        write(&root, "pkg/nested/lib/n.dart", "class N {}\n");
        write(&external, "pubspec.yaml", "name: external\n");
        write(&external, "lib/e.dart", "class E {\n  void hi() {}\n}\n");
        // The dependency's own test tree: unreachable by import, and never
        // part of the oracle's analysis — the 18k-file closure shape.
        write(&external, "test/never_analyzed.dart", "class InTest {}\n");
        write(&parent, "sdk/version", "3.13.1\n");
        write(
            &parent,
            "sdk/lib/libraries.json",
            r#"{"vm": {"libraries": {"core": {"uri": "core/core.dart"}}}}"#,
        );
        write(
            &parent,
            "sdk/lib/_internal/allowed_experiments.json",
            r#"{"version": 1, "experimentSets": {"sdkExperiments": []}, "sdk": {"default": {"experimentSet": "sdkExperiments"}}, "packages": {}}"#,
        );
        // Canonicalize before the pub faces resolve (the spelling universe).
        let root = root.canonicalize().expect("workspace root resolves");
        let external = external.canonicalize().expect("external root resolves");
        let config_dir = root.join(".dart_tool");
        let config = Arc::new(
            PackageConfig::parse(
                &std::fs::read_to_string(config_dir.join("package_config.json")).expect("config"),
            )
            .expect("valid config"),
        );
        let lock = LockFile::parse("packages: {}\nsdks:\n  dart: \">=3.5.0 <4.0.0\"\n")
            .expect("valid lock");
        let root_pubspec = Pubspec::parse("name: t\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\n")
            .expect("valid pubspec");
        let graph = build_graph(
            &config,
            &lock,
            &root_pubspec,
            &std::collections::BTreeMap::new(),
            None,
            &config_dir,
        )
        .expect("graph");
        let engine = Engine::new(EngineConfig {
            store: memory_store(),
            sdk: SdkSnapshot::load(&parent.join("sdk"), None).expect("synthetic SDK loads"),
            packages: PackageTable::build(&config, &graph, &config_dir).expect("table"),
            pub_config: config,
            config_dir,
            context_roots: Vec::new(),
            semdiag: Some(crate::semdiag::diagnoser()),
            target: DEFAULT_TARGET.to_owned(),
            declared_variables: FxHashMap::default(),
            experiments: Vec::new(),
        })
        .expect("engine");
        (root, external, engine)
    }

    /// The closure-width post (#2595): discovery walks the workspace bound
    /// only — the root package and the in-tree nested package — and never
    /// the out-of-tree dependency package, whatever the config lists. The
    /// oracle's `PackageConfigWorkspace` roots at the innermost
    /// package-config file and its folder walk covers that tree; the
    /// dependency's own files (its `test/` tree included) are resolution
    /// targets, never analysis surface.
    #[test]
    fn discovery_walks_the_workspace_bound_only() {
        let (root, external, mut engine) = bounded_workspace_engine();
        let stats = engine.discover_workspace().expect("discover");
        assert_eq!(
            stats.file_count, 2,
            "a.dart and pkg/nested/lib/n.dart — nothing under the external tree"
        );
        assert!(
            engine
                .file_table()
                .try_file_id(&root.join("lib/a.dart"))
                .is_some()
                && engine
                    .file_table()
                    .try_file_id(&root.join("pkg/nested/lib/n.dart"))
                    .is_some(),
            "the root's and the in-tree nested package's files discovered"
        );
        for path in ["lib/e.dart", "test/never_analyzed.dart"] {
            assert!(
                engine
                    .file_table()
                    .try_file_id(&external.join(path))
                    .is_none(),
                "the out-of-tree dependency's {path} must not be discovered"
            );
        }
    }

    /// The resolution post: the out-of-tree dependency still resolves —
    /// its interface loads lazily through the dep index (import-driven,
    /// row-silent), so the workspace file's rows see the dep's declared
    /// faces with no `uri_does_not_exist` staleness and no dep-tree rows.
    #[test]
    fn out_of_bound_dependencies_resolve_through_the_lazy_index() {
        let (root, external, mut engine) = bounded_workspace_engine();
        engine.discover_workspace().expect("discover");
        let diagnostics = engine
            .analyze(&[], &mut |_| {}, &CancellationToken::default())
            .expect("analyze completes");
        let entry = external.join("lib/e.dart");
        assert!(
            engine.state.deps.units.contains_key(
                &engine
                    .state
                    .files
                    .try_file_id(&entry)
                    .expect("interned by the dep load")
            ),
            "the imported dep file loads through the lazy interface index"
        );
        assert!(
            diagnostics.iter().all(|row| {
                engine
                    .state
                    .files
                    .path(row.file)
                    .is_none_or(|path| !path.starts_with(&external))
            }),
            "dependency files stay row-silent: {diagnostics:?}"
        );
        let importer = diagnostics.iter().any(|row| {
            engine
                .state
                .files
                .path(row.file)
                .is_some_and(|path| path == root.join("lib/a.dart"))
                && row.code.name.contains("uri_")
        });
        assert!(
            !importer,
            "the workspace importer reports no URI-layer staleness: {diagnostics:?}"
        );
    }

    /// The loader-parity pin: the parallel dep-closure loader (the
    /// production arm — parallel discovery/interface compute, serial
    /// interning replay and install) and the original serial loader must
    /// produce the same dependency units byte for byte on the same input.
    /// Compared faces: the element model's canonical API signature, the
    /// directives, the declaration capture, the resolved targets (as
    /// paths), the settled version, and the content id — plus the load
    /// failure tally. Dead columns (diagnostics, `api_signature`,
    /// `doc_imports`) are excluded by design: a dependency unit never
    /// reports rows, so the interface-only tier leaves them empty.
    #[test]
    fn dep_closure_serial_and_parallel_loaders_agree() {
        let (_root, _external, mut engine) = bounded_workspace_engine();
        engine.discover_workspace().expect("discover");
        engine
            .analyze(&[], &mut |_| {}, &CancellationToken::default())
            .expect("analyze completes");
        let (parallel_faces, parallel_total) = crate::deps::dep_faces_for_test(&engine.state);
        let parallel_failures = engine.state.deps.load_failures;
        assert!(
            !parallel_faces.is_empty(),
            "the lazy closure loaded at least one dependency unit"
        );
        let serial_failures = crate::deps::reload_serial_for_test(&mut engine.state);
        let (serial_faces, serial_total) = crate::deps::dep_faces_for_test(&engine.state);
        assert_eq!(
            serial_total, parallel_total,
            "total dep-unit face digest must match the serial loader's"
        );
        assert_eq!(
            serial_faces, parallel_faces,
            "per-unit dep faces must match the serial loader's"
        );
        assert_eq!(
            serial_failures, parallel_failures,
            "load-failure tally must match the serial loader's"
        );
    }
}
