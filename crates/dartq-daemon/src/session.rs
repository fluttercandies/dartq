//! The session: one [`Runtime`] (the tagless default analysis context plus
//! every declared configuration fork) plus the per-agent overlays, the
//! publish-diff baseline, the delta cursor, and the debounced snapshot
//! sink. All engine and scheduler calls happen here, synchronously, on
//! the main-loop thread (CPU-bound work, no lock contention by
//! construction).
//!
//! # Task flow
//!
//! Intake (a notification or request arrives) only *stages* work: a sync
//! enqueues one write task plus the diagnostics read the publish push rides
//! on, a `dartq/*` request attaches to (or enqueues) one read task, stamped
//! with the context's epoch at enqueue. Execution
//! happens at the single [`Session::service`] drain point, in the
//! scheduler's writer-priority order — every staged write applies before any
//! read analyzes, so N batched edits collapse into one apply + one analysis,
//! and a read enqueued before a write still answers with the post-write
//! view. `dartq/cancel` cancels per id (rust-analyzer's posture): the
//! coalesced read is partitioned — the cancelled id answers
//! `RequestCancelled`, its co-riders re-attach to a read re-stamped at the
//! fresh epoch (mirroring the write re-stamp), and when a write survives
//! with no request left riding on the read, a *zero-request read* is
//! re-stamped with it so the publish diff still drains — an edit+cancel
//! batch can never leave the client's diagnostics stale.
//!
//! # Fix dispatch off the main loop
//!
//! `dartq/fix` and `dartq/assists` stage like reads — one task per request
//! on the default context's epoch, `Interactive` (a client waits) — so a
//! cancel that advances the epoch voids them for free. At the drain the
//! task does not run inline: the plugin handshakes and the per-hit
//! `request/fixes` round trips (each bounded by the manifests' budgets,
//! their sum unbounded) would hold the loop. The job moves to one worker
//! thread (at most one at a time — the host set is one exclusive request
//! surface); the main loop keeps serving edits, reads, publishes, and
//! cancels, wakes on the worker's completion through a session-owned
//! channel, and posts the answer then. A wall-clock budget
//! (`FIX_TIME_BUDGET`) answers the request even when the worker is still
//! running — the slow-plugin worst case degrades to one abandoned dispatch,
//! never a wedged session; the late result is discarded when it lands. A
//! `dartq/fixProgress` notification rides the turn's notification pipeline
//! when the dispatch starts, so a client sees the work begin.
//!
//! The off-loop invariants: a fix job never blocks the select loop (the
//! dispatch returns at the spawn — staging, the progress notice, and the
//! completion drain are the loop's whole duty), and the completion drain
//! (`Session::complete_fix` → `absorb_fix`) is the one mutation point
//! for fix state: the worker only mails its `FixMail`; a cancel or the
//! `FIX_TIME_BUDGET` expiry only flags the in-flight run, and a flagged
//! run's late mail drops without answering. The worker body is itself a
//! panic boundary (#947 F5): a panicking job answers `INTERNAL_ERROR`,
//! logs, and still mails — the slot frees and the host set comes home.
//! Ordering caveat: the epoch
//! pins staging order, not worker execution — a running dispatch reads the
//! workspace from disk through the plugin hosts, so its reads can
//! interleave with the overlay writes of later batches; the answer
//! reflects the disk state the worker observed, not the overlays a
//! concurrent analysis sees.
//!
//! # Context routing
//!
//! The runtime holds one context per declared `dartq.yaml` row (assembled
//! at the shell edge — SDK and packages per context, every store wired to
//! one shared [`dartq_engine::ContentPool`] through
//! [`dartq_engine::pooled_memory_store`], the #483 construction contract;
//! [`SessionRuntime::pooled_mapped_store`] is the default-on posture
//! rebinding every context's store to one shared
//! [`dartq_engine::MappedContentPool`]
//! at assembly, same identity contract over page-cache-backed slots;
//! `false` opts out and keeps the caller-built stores)
//! plus the tagless default. A `dartq/*` request's `context` tag routes it
//! to that context's engine; a base write (a `dartq/sync`, a watch batch,
//! an overlay commit) fans out to every context — content is not a fork
//! dimension — and only the default context's base analysis drains the
//! publish diff (the resident diagnostics view).
//!
//! # Agent views
//!
//! `overlay.set`/`overlay.clear` stage per-agent `path → content` deltas on
//! the session (bounded: cleared on teardown, capped count). A request
//! carrying `agent_id` must see that agent's view, so the drain partitions
//! its read task's requests into view groups — base first (its analysis
//! also feeds the publish diff; publishes never leak an agent view), then
//! one group per agent in first-appearance order. Each group materializes
//! its view onto the ONE shared engine: the group's overlay contents are
//! `set_content` over the base (base bytes captured at wear time — pending
//! content lands first, so a base edit that already applied underneath can
//! never be captured over), analyzed once, and answered; the next group
//! first restores the previous wear through the `worn` scratch. Every drain
//! ends by restoring the base view, so between turns the engine is
//! base-resident and captures never lie.
//!
//! Within one group the answering itself fans out (#487): the analyzed
//! view is `&`-shared across answer workers over a job queue, so k
//! coalesced requests cost one analysis plus `ceil(k / workers)` answer
//! passes instead of k serial ones. The analysis (and the agent-view
//! materialization) stays single-owner — `Engine::analyze` is `&mut` by
//! contract, the one serialization the single-writer engine imposes.
//!
//! The tradeoff is deliberate: per-agent engines would hold one full
//! derived state (tokens, AST arenas, indexes — a small multiple of source
//! bytes) per agent; materialization holds exactly one plus the sparse
//! per-agent deltas, at the cost of re-analyzing the overlapped libraries
//! per view switch — bounded by the overlay size, never the workspace.
//!
//! # Delta cursor
//!
//! A per-session monotonic counter bumps once per applied content change
//! staged through the session — a queued write's apply (a `dartq/sync`
//! batch, a watch sync, an `overlay.commit` merge) or an `overlay.set`.
//! The startup sweep's discovery is the cursor-0 baseline, not a change:
//! a fresh session echoes `since: 0`. The changed map records each
//! explicitly written path's last-change cursor. `since:` answers filter
//! rows by that table and echo the current cursor. Cascade-invalidated
//! dependents are deliberately not marked: the changed set is the files
//! the client wrote.
//!
//! # Analyzed set — the whole-root contract
//!
//! The session's analyzed set is the `analysis.setAnalysisRoots`
//! equivalent: the whole workspace tree from the session's bound (the
//! directory holding `package_config.json`) down, expanded through the
//! same context-root machinery the oracle's `ContextLocator` runs —
//! every package root inside the bound **plus** every discovered nested
//! self-resolved context root (a directory carrying its own
//! `pubspec.yaml` + `.dart_tool/package_config.json`, the
//! `packageConfigFileToUse != containingRoot.packagesFile` trigger of
//! context_locator.dart:305-307), each carved out of its enclosing root's
//! walk (`containingRoot.excluded.add(folder)`) and walked whole: dot
//! paths never enter, the governing options' `exclude` globs prune per
//! declaring directory, and no root descends into another. Per-file
//! options resolve the deepest governing `analysis_options.yaml`
//! (`deepest_containing` over the located map — the oracle's
//! `optionsFileMap`).
//!
//! **This face's oracle is the analysis server's behavior on an
//! identical `setAnalysisRoots` call — not `dart analyze <target>`.**
//! The CLI face's target scoping is a *filter* over this same set (the
//! shared `covered` rule the `dartq/analyze` pull applies to its
//! targets), never a different analyzed set: a root-wide file outside
//! every target still lands in the publish pushes and the unfiltered
//! diagnostics, exactly as the server's whole-root errors notifications
//! cover it. Differential runs against this face must therefore build
//! the oracle answer from `analysis.setAnalysisRoots(<bound>)` on the
//! same tree — never from a `dart analyze` invocation, whose
//! `includedPaths` scoping drops precisely the rows this face exists to
//! surface.
//!
//! # Warm-turn answers (#4240)
//!
//! A quiet warm turn's rendered `dartq/analyze` answer is a pure function
//! of the engine content and the answer's fixed inputs (targets, format,
//! workspace advisory, package stamp) — but the engine turn it rides
//! revalidates the whole-library replay (~1.0-1.5 s `analyze_ms` on a
//! monorepo) to prove the tree quiet, every turn. The answer cache turns
//! that proof around: the freshness walk has already stat'ed the tree at
//! the drain seam (`Session::refresh_workspace_state`), so a base group
//! whose every request is a rendered analyze the cache holds under the
//! current epoch answers from the cache and skips the engine turn whole —
//! lookup strictly before the revalidation, never a partial one. The
//! cache holds the answers' serialized bytes (#4258): a hit re-serves
//! them verbatim (`AnswerPayload::Wire`, an `Arc` bump per request — no
//! value materialized, nothing re-serialized; byte identity holds by
//! construction, the served bytes being the bytes the answering turn
//! serialized). The
//! epoch bumps (and the cache drops) at every state change the frozen
//! answer would observe: an applied write, a refresh pass that reloaded
//! or removed anything (or could not look), a changed workspace advisory,
//! and a universe rebuild. An agent view, a plugin-hosting session, or a
//! due publish diff never serves cached (the agent's wear and the plugin
//! cycle are observables the base epoch does not cover); any miss takes
//! today's full path unconditionally and re-arms the cache on the way
//! out. The routed answer's package stamp is the caller's belt: a cache
//! that somehow served stale universe bytes is refused client-side, never
//! printed.
//!
//! # Store hygiene (daemon-audit findings 2, 5)
//!
//! The runtime's shared overlay store is garbage-collected at the turn
//! boundary once a threshold of dead contents has accumulated
//! ([`Runtime::sweep`] is O(live), so idle sessions pay nothing), and each
//! scheduler task executes inside a `catch_unwind` boundary: a panicking
//! engine turn answers its requests `INTERNAL_ERROR` and the session
//! survives instead of taking the process down.
//!
//! The panic boundary holds no lock: the session owns the engine
//! exclusively and every engine call runs on the main-loop thread through
//! `&mut self`, so a panic cannot poison a shared mutex and there is
//! nothing to recover with `into_inner`. What a panic taints is engine
//! state, so the boundary treats it as untrusted: the panicking view group
//! answers its requests `INTERNAL_ERROR`, a best-effort base restore
//! (itself panic-contained) hands the next group the cleanest view
//! achievable, and the turn's remaining groups still analyze and answer —
//! containment is per group (#690), never session-wide. The plugin weave
//! (its only plugin-row exposure) is contained a level finer still: a
//! panic there skips the cycle's findings but keeps the group's engine
//! rows flowing, and it is attributable, so it penalizes immediately.
//! Repeat offenders, and any panic that keeps recurring on the
//! plugin-bearing group (`PLUGIN_PANIC_LIMIT` strikes, never reset),
//! disable the whole plugin set for the session through the same
//! one-shot-crash-row degrade the transport's restart-budget exhaustion
//! uses. Nothing is masked: the shell's panic hook reports every panic
//! once (payload, thread, location) and the catching boundary logs its
//! recovery on stderr, so no payload is printed twice; the affected
//! requests see the internal-error tier.
//!
//! # The contained-panic publish fallback (#1310)
//!
//! A panic on the publish-carrying base group defers the publish diff; the
//! baseline contract retries it on the next intake. When the client has
//! nothing further to send — the cold-start shape where the whole opening
//! batch is consumed by the very turn that panicked — that deferral would
//! sit publishless forever. So the containment schedules ONE self-driven retry
//! turn (`PUBLISH_RETRY_DELAY` after the panic, fired through the main
//! loop's deadline-bounded receive — no timer thread): the default
//! context's publish-carrying read re-enqueues and drains with no client
//! input. The retry is one-shot per event: if its own analysis is
//! contained too, self-driven retries stop for that content until the next
//! applied write lifts the stop (a deterministically panicking corpus must
//! not churn re-analyses), and the session degrades back to the
//! next-intake behavior with one stderr line per cycle.
//!
//! # Tier mapping
//!
//! A task's [`Tier`] is fixed where it enters the scheduler, at enqueue: a
//! read task is `Interactive` only when a `dartq/*` request created it (a
//! client waits on the answer); everything else is `Normal` — overlay
//! writes (`dartq/sync` and watch batches alike), the publish-carrying
//! reads they enqueue, and the startup sweep's first analysis.
//! `Background` is the warm lane's tier (#2739): each context whose
//! engine has warm work armed carries one queued warm task, stepped once
//! per drain behind every write and read — the scheduler's own tier
//! order is the "foreground always wins" guarantee, and an epoch bump
//! voids a queued warm task like any other. Tier never changes after
//! enqueue: a request attaching to an already-queued read keeps that
//! read's tier (drain order is unaffected while one read serves the
//! whole turn anyway; the distinction bites across contexts).
//!
//! # Snapshot persistence (#306)
//!
//! The sink is debounced by a last-apply timestamp: while it is dirty, the
//! main loop bounds its receive by the window's remaining time, so the save
//! runs at the deadline even when the daemon then sits idle (and regardless
//! of the window at session end). Save failures log and continue: the
//! accelerator invariant makes an unwritten generation a future miss, never
//! an error.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::collections::hash_map::Entry;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use dartq_commands::Verbosity;
use dartq_commands::discover::DiscoverError;
use dartq_commands::fix::{self, PluginHosts};
use dartq_commands::workspace::{WorkspaceAdvisory, engine_config_with_advisory};
use dartq_diagnostics::{DARTQ_SOURCE_REJECTED, Diagnostic, FileId};
use dartq_engine::{
    CancellationToken, Cancelled, ContextConfig, ContextId, Engine, EngineConfig, EngineError,
    EngineEvent, OverlayChange, PersistedFacts, Runtime, Tier,
};
use dartq_pub::PackageConfig;
use dartq_source::{MAX_SOURCE_BYTES, SourceText};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::json;
use thiserror::Error;

use dartq_snapshot::{SnapshotConfig, SnapshotStore};

use crate::commands::{self, Request};
use crate::debug::{DebugDispatch, DebugJob};
use crate::jsonrpc::{Notification, RequestId, Response};
use crate::plugins::{self, PluginSet};
use crate::uri;
use crate::wire;

/// The debounce window between the last overlay apply and the snapshot
/// generation save (#306): 500 ms. While a save is pending the main loop's
/// idle receive is bounded by the window's remainder, so an idle daemon
/// wakes to save — no timer thread.
pub(crate) const SNAPSHOT_DEBOUNCE: Duration = Duration::from_millis(500);

/// The per-runtime memory budget every session context runs under (the
/// `memory.limit_mib` default, 2048 in the config sample): over
/// budget, each context's engine degrades tier-by-tier and reports each
/// step as `dartq/memory_degraded` instead of growing without bound.
const DEFAULT_MEMORY_LIMIT_MIB: u64 = 2048;

/// The runtime a session runs under: the CLI shell's runtime flags
/// (`--memory-limit`/`--cache-size-limit`/`--trace-events`, #1088),
/// applied to the context engines at assembly. The default is the
/// standing posture — the 2048 MiB budget, no trace sink, no L3
/// content-store cap, the shared mapped store armed (#1842).
pub struct SessionRuntime {
    /// Per-context memory budget in MiB: every context arms
    /// the sampled-RSS ladder at assembly; over budget the engine degrades
    /// tier-by-tier and reports each step as `dartq/memory_degraded`.
    pub memory_limit_mib: u64,
    /// The JSONL trace sink: one sink is one writer, so it arms the
    /// default (tagless) context's engine only — declared extra contexts
    /// run untraced. `None` constructs nothing and touches no event path.
    pub trace: Option<dartq_engine::event::TraceSink>,
    /// The L3 content-store cap in bytes, armed on every context at
    /// assembly and on every universe rebuild. `None` keeps the store
    /// unarmed — the analyze face arms it unconditionally in its shell
    /// ([`dartq_engine::store::DEFAULT_SIZE_LIMIT`]); the resident serve
    /// shell arms the same default, or a session sits cold across
    /// spawns. `Some` overrides the cap.
    pub content_store_limit: Option<u64>,
    /// The shared mapped-store posture, default on (#1842): assembly
    /// rebinds every context's content store to
    /// [`dartq_engine::pooled_mmap_store`] over ONE shared
    /// [`dartq_engine::MappedContentPool`] — each distinct content is held
    /// once across all contexts through one refcounted slot, and canonical
    /// file text stays on evictable page-cache mappings instead of the
    /// anonymous heap. The configs' own `store` fields are replaced (the
    /// flag owns store construction). `false` opts out and keeps the
    /// caller-built stores as-is — the A/B posture for the store
    /// decomposition comparison.
    pub pooled_mapped_store: bool,
    /// The serve-early opt-in at session scope (#4268): `dartq daemon
    /// --serve-early` turns it on for the session. Every base-view
    /// `dartq/analyze` then answers per-file asks before the workspace
    /// settles, each answer carrying `settle: "may-precede-settle"`. The
    /// per-request `serve_early` parameter still opts a single ask in on
    /// an unflagged session; either source sets the request's flag — the
    /// session flag has no per-request opt-out. `false` keeps the
    /// per-request-only posture (the default).
    pub serve_early: bool,
}

impl Default for SessionRuntime {
    fn default() -> Self {
        Self {
            memory_limit_mib: DEFAULT_MEMORY_LIMIT_MIB,
            trace: None,
            content_store_limit: None,
            pooled_mapped_store: true,
            serve_early: false,
        }
    }
}

/// The read-parallel contract (#487): a view group's coalesced requests
/// answer across the shared engine view on the answer workers, so the
/// engine must be `Sync`. Writes stay single-owner (`&mut`, the exclusive
/// analysis phase), and the engine's one interior-mutable cell — the string
/// table — is mutex-guarded by its own contract. Asserted at compile time
/// so an engine-side regression fails this crate's build, never a worker at
/// runtime.
const _: () = {
    const fn assert_sync<T: Sync>() {}
    assert_sync::<dartq_engine::Engine>();
};

/// The answer fan-out's worker cap: beyond it, spawn cost and scheduler
/// contention outweigh the marginal answering parallelism (each worker
/// shares one engine view — queries, JSON shaping — never the analysis).
const MAX_ANSWER_WORKERS: usize = 8;

/// The overlay-store GC threshold (daemon-audit finding 2): sweep once this
/// many new shared-store contents have accumulated since the last sweep.
/// Each content is one whole document text, so the garbage ceiling is
/// threshold × file size; the sweep itself is O(live entries).
const GC_CONTENTS_THRESHOLD: usize = 64;

/// The overlay-store GC byte watermark (#947 F7): sweep once this many
/// content bytes have been stored since the last sweep. The entry threshold
/// above bounds garbage by count, but 64 entries of large documents would
/// still be hundreds of MiB resident before any sweep fired — so the byte
/// tally bounds the ceiling too. 256 MiB: far above any real editing
/// window's dead content, so ordinary sessions still sweep on the entry
/// count, while huge-document traffic sweeps on bytes. The #952 inflow caps
/// frame the watermark's meaning — each staged set is bounded (16 MiB per
/// wire frame, 64 MiB per `overlay.set`), so the resident garbage stays
/// under this watermark plus one write batch's bounded inflow.
const GC_BYTES_SINCE_SWEEP: u64 = 256 << 20;

/// The live agent-overlay cap: `overlay.set` naming an agent beyond it is
/// answered `INVALID_PARAMS` (clear one first). Teardown paths —
/// `overlay.clear`, session end — evict deterministically; the cap only
/// stops a client from growing the table without bound.
const MAX_AGENTS: usize = 256;

/// One agent's staged-overlay file ceiling (#947 F3): `overlay.set` merging
/// an agent past it is rejected `INVALID_PARAMS`. 64 files — a whole
/// package's worth of simultaneous agent edits is far below; the bound keeps
/// one agent's staged table (and the commit's clone) small regardless of
/// what the RPC declares.
const MAX_OVERLAY_FILES: usize = 64;

/// One agent's staged-overlay byte ceiling (#947 F3): the sum of staged
/// `file.bytes` past it is rejected `INVALID_PARAMS`. 64 MiB — an order of
/// magnitude above real document traffic (the wire frame cap is 16 MiB per
/// message); the bound caps the staged set and makes `commit_overlay`'s
/// clone-then-write transient provably small.
const MAX_OVERLAY_BYTES: usize = 64 << 20;

/// The session-wide staged-overlay byte ceiling (#962 P3-2): the sum of
/// every live agent's staged `file.bytes` past it is rejected
/// `INVALID_PARAMS`. The per-agent cap alone leaves a 16 GiB theoretical
/// residency (`MAX_AGENTS` × `MAX_OVERLAY_BYTES`); 256 MiB — the order
/// of the store's GC watermark — bounds the whole staged table to a few
/// hundred MiB worst case, while real agent traffic (KiB-scale documents)
/// never approaches it.
const MAX_OVERLAY_TOTAL_BYTES: usize = 256 << 20;

/// The delta-cursor table's path cap (#947 F8): `changed` grows one entry
/// per distinct written path, and edits merge last-wins, but a session that
/// never deletes files would otherwise grow it for its whole life. Past the
/// cap the lowest cursors evict — those are the rows only a client paging
/// from a very old `since` could still ask about, and the delta contract
/// for them is "re-sync without `since`". `65_536` paths ≈ 10 MiB of
/// bookkeeping at ~150 B/entry, orders above any real editing session.
const MAX_DELTA_PATHS: usize = 65_536;

/// The session live-path ceiling (#1887 D1): the set-content intake
/// refuses any batch that would push the engine's interned-path count past
/// it, answering `INVALID_PARAMS`. `FileTable` ids are immortal — every
/// distinct admitted path interns one forever and raises the slot arenas'
/// floor — and the memory-budget ladder sheds only recomputable caches, so
/// this admission gate is the structural bound the ladder cannot be. The
/// count is a session-lifetime count of distinct admitted paths (read off
/// the engine's own intern count, no parallel counter), not a per-delta cap
/// ([`MAX_DELTA_PATHS`] is that). 262,144 paths — 2.6× the 100k-file
/// release corpus: a legit workspace plus normal edits never trips it;
/// only adversarial distinct-path churn does. The overlay faces need no
/// gate: `MAX_AGENTS × MAX_OVERLAY_FILES` (16,384) is already a fixed
/// structural bound an order below this ceiling.
const SESSION_MAX_LIVE_PATHS: usize = 262_144;

/// The repeat-offender ladder (#690): unattributable panics on the
/// plugin-bearing group (the default context's base view) tolerate this
/// many strikes before the whole plugin set is disabled for the session.
/// Small by design — a panic re-fires deterministically — and the count
/// never resets, mirroring the transport's never-resetting restart budget.
const PLUGIN_PANIC_LIMIT: u32 = 3;

/// The contained-panic publish fallback's one-shot retry delay (#1310): how
/// long the session waits after a base-analysis panic before the deferred
/// publish turn re-runs without client input. Short on purpose — the panic
/// already cost a full analysis, and when no further intake is coming this
/// retry is the client's only path to diagnostics — and bounded by
/// construction: one pending retry at a time, one shot per panic event (a
/// retry that is contained again stops the ladder until the next applied
/// write).
const PUBLISH_RETRY_DELAY: Duration = Duration::from_millis(100);

/// The warm lane's idle tick (#2739): while warm work is armed or queued
/// the main loop bounds its receive by this, so a quiet session steps the
/// `Tier::Background` lane instead of stalling until the next intake.
/// Longer than the publish retry — warming is a latency optimization,
/// never a correctness path — while short enough that a restart-scale
/// miss set (the face pass is `WARM_STEP_FILES`-bounded per step) still
/// converges during a reading pause. Every tick is a full drain, so
/// intake landing between ticks preempts the lane for free.
const WARM_TICK: Duration = Duration::from_millis(25);

/// The wall-clock ceiling for one fix/assists dispatch (
/// isolation posture at session granularity). The manifests' own budgets
/// (`request_ms × (retries + 1)`, defaults 10 s × 4) bound each plugin
/// round trip; their sum over N plugins × M hits is unbounded, so the
/// session caps the whole dispatch: past the budget the request answers an
/// internal error and the in-flight work is abandoned (its result is
/// discarded when it lands — the host set still returns through the
/// completion mail, so nothing leaks). Generous enough that only a
/// genuinely wedged plugin set ever hits it; finite so the session never
/// hangs on one.
const FIX_TIME_BUDGET: Duration = Duration::from_mins(2);

/// The fix workers' completion-mailbox capacity. One dispatch runs at a
/// time (the host set is one exclusive surface) and its slot frees only
/// when the main loop consumes the completion mail, so one in-flight mail
/// is the structural ceiling; the bound turns that invariant into an
/// enforced one — a producer beyond it meets the worker's blocking send
/// (backpressure into the main loop's per-turn drain), never unbounded
/// mailbox growth. The drain is guaranteed while the session lives (every
/// loop turn runs the completion drain), and a session gone drops the
/// receiver, so a late send fails harmlessly and the mail's host set tears
/// down kill-only in its `Drop`.
const MAX_QUEUED_FIX_MAILS: usize = 1;

/// One agent's staged view: the files whose content the agent's
/// requests see instead of the base view. Base bytes are never stored here —
/// they are captured from the engine at wear time and restored through the
/// turn's `worn` scratch, so a base edit between staging and analysis can
/// never be served stale.
#[derive(Default)]
struct AgentOverlay {
    files: FxHashMap<PathBuf, OverlayEntry>,
}

/// One staged entry in an agent's overlay: whole-file replacement bytes,
/// or a tombstone — the agent's view excludes the path (a base-resident
/// file is removed from the view at wear time; a committed tombstone
/// deletes the worktree file, the agent's declared end state).
enum OverlayEntry {
    Content { bytes: Vec<u8>, set_at: u64 },
    Removed { set_at: u64 },
}

impl OverlayEntry {
    /// The delta-cursor stamp (the changed-file cursor for this agent's
    /// view of the path).
    fn set_at(&self) -> u64 {
        match self {
            Self::Content { set_at, .. } | Self::Removed { set_at } => *set_at,
        }
    }

    /// The staged byte length — a tombstone is a marker, not content.
    fn len(&self) -> usize {
        match self {
            Self::Content { bytes, .. } => bytes.len(),
            Self::Removed { .. } => 0,
        }
    }

    /// The staged replacement bytes; `None` for a tombstone.
    fn content(&self) -> Option<&[u8]> {
        match self {
            Self::Content { bytes, .. } => Some(bytes),
            Self::Removed { .. } => None,
        }
    }
}

/// One `dartq/overlay.set` entry as parsed: replacement bytes, or the
/// `null` tombstone (the agent's view excludes the path).
pub enum StagedFile {
    Bytes(Vec<u8>),
    Removed,
}

impl StagedFile {
    /// The staged byte length — a tombstone is a marker, not content.
    fn len(&self) -> usize {
        match self {
            Self::Bytes(bytes) => bytes.len(),
            Self::Removed => 0,
        }
    }
}

/// The base content a worn path must be restored to.
#[derive(Clone)]
enum WornBase {
    /// The base bytes, captured post-write at wear time.
    Content(Vec<u8>),
    /// The path exists only in agent overlays; the base view lacks it.
    Absent,
}

/// Session failures the server can only report, not fix.
#[derive(Debug, Error)]
pub enum SessionError {
    /// Workspace discovery or an overlay restore hit an unreadable file.
    #[error("filesystem access failed: {0}")]
    Io(#[from] io::Error),
    /// The request's task was stale at the drain (its epoch was superseded
    /// by a cancel); completed work stays cached, and nothing was produced.
    #[error("analysis cancelled")]
    Cancelled,
    /// A `dartq/*` request's parameters name no valid target (the CLI's
    /// usage tier, surfaced as `INVALID_PARAMS`).
    #[error("{0}")]
    InvalidParams(String),
    /// A `dartq/*` command aborted after a usable request (the CLI's
    /// internal tier, surfaced as `INTERNAL_ERROR`).
    #[error("{0}")]
    Internal(String),
}

impl From<Cancelled> for SessionError {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

/// One pending `dartq/diagnostics` push: the file's whole current
/// diagnostic set (a push replaces the client's set for that URI).
#[derive(Debug)]
pub struct Publish {
    pub uri: String,
    pub diagnostics: Vec<wire::Diagnostic>,
}

/// The advisory's single wire row (the publish push and the `dartq/analyze`
/// pull share it): an INFO row anchored at the config path — the CLI
/// analyze face's anchor — carrying the assembly's message. The empty range
/// is the row's whole extent: the advisory names a file, not a span.
fn advisory_row(advisory: &WorkspaceAdvisory) -> wire::Diagnostic {
    wire::Diagnostic {
        range: wire::Range {
            start: wire::Position {
                line: 0,
                character: 0,
            },
            end: wire::Position {
                line: 0,
                character: 0,
            },
        },
        severity: 3,
        code: advisory.code().name.to_owned(),
        source: "dartq".into(),
        message: advisory.message(),
    }
}

/// The span-capacity rejection's single wire row (#1549): an INFO row
/// anchored at the rejected file — the empty range names a file, not a
/// span, the advisory row's same posture. The message carries the CLI
/// analyze face's rejection clause (`rejection_notice`, #1543) minus the
/// path: the row's URI field already carries it.
fn rejection_row() -> wire::Diagnostic {
    wire::Diagnostic {
        range: wire::Range {
            start: wire::Position {
                line: 0,
                character: 0,
            },
            end: wire::Position {
                line: 0,
                character: 0,
            },
        },
        severity: 3,
        code: DARTQ_SOURCE_REJECTED.name.to_owned(),
        source: "dartq".into(),
        message: format!(
            "source exceeds the {MAX_SOURCE_BYTES}-byte analysis capacity; \
             the file is excluded from analysis"
        ),
    }
}

/// The apply-path event collector (#1549): `SourceRejected` is the one
/// event the session observes — every other kind keeps its drop-here
/// posture — collected as `(path, rejected byte size)` pairs for
/// [`Session::note_rejections`]. Shared by every apply site (the write
/// task's overlay apply, the read's analysis, the wear and base-restore
/// barriers), so the rejection policy lives in exactly one match arm.
fn rejection_collector(out: &mut Vec<(PathBuf, u64)>) -> impl FnMut(EngineEvent) + '_ {
    move |event| {
        if let EngineEvent::SourceRejected { path, len } = event {
            out.push((path, len));
        }
    }
}

/// One answered request's payload: a rendered value, or the verbatim wire
/// bytes a cache hit re-serves (#4258). The wire form is the answer's own
/// serialization — exactly the bytes `serde_json::to_vec` produced over the
/// value at store time — so a hit re-serves them without materializing a
/// value and without re-serializing; the value form is a fresh render the
/// write path serializes as before.
#[derive(Debug, Clone)]
pub enum AnswerPayload {
    /// A freshly rendered answer, not yet serialized.
    Value(serde_json::Value),
    /// A cached answer's serialized bytes, served verbatim.
    Wire(std::sync::Arc<[u8]>),
}

impl AnswerPayload {
    /// The payload as a value: borrowed for a fresh render, deserialized on
    /// demand for the wire form (a test convenience — the write path
    /// splices the wire form and never calls this).
    #[cfg(test)]
    fn as_value(&self) -> std::borrow::Cow<'_, serde_json::Value> {
        match self {
            Self::Value(value) => std::borrow::Cow::Borrowed(value),
            Self::Wire(bytes) => {
                std::borrow::Cow::Owned(serde_json::from_slice(bytes).expect("cached bytes parse"))
            }
        }
    }

    /// The payload's serialized bytes — the write path's unit (a test
    /// convenience; production splices or serializes directly).
    #[cfg(test)]
    fn as_bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        match self {
            Self::Value(value) => {
                std::borrow::Cow::Owned(serde_json::to_vec(value).expect("answers serialize"))
            }
            Self::Wire(bytes) => std::borrow::Cow::Borrowed(bytes),
        }
    }
}

/// What one [`Session::service`] turn produced, in drain-execution order.
#[derive(Default)]
pub struct Turn {
    /// Publishes from the turn's base analysis: the per-file diagnostic
    /// diff against the published baseline — plus the span-capacity
    /// rejection advisories the turn's apply paths staged (#1549).
    pub publishes: Vec<Publish>,
    /// Server→client notifications the turn staged (the fix dispatch's
    /// progress notice; the same pipeline the publishes ride).
    pub notifications: Vec<Notification>,
    /// One entry per attached request; `Err` marks a request whose task was
    /// stale at the drain (cancelled) or whose parameters named no valid
    /// target, and produced nothing.
    pub answers: Vec<(RequestId, Result<AnswerPayload, SessionError>)>,
}

/// One read task's per-view request group: the agent name (`None` is the
/// base view) with the view's queued requests.
type ViewGroup = (Option<String>, Vec<(RequestId, Request)>);

/// The warm-turn answer cache's key (#4240): the context whose engine view
/// answered, the canonical target set (variant-tagged, path-sorted,
/// deduped, NUL-separated — asks that name the same coverage in a
/// different order share one entry), and the rendered format. Verbosity
/// needs no leg: the parse pins the rendered arm to compact, and the
/// rendered bytes never read it.
type AnswerKey = (ContextId, Vec<u8>, commands::RenderFormat);

/// The key for one request, `None` when the request is not a cacheable
/// rendered base-view analyze (another face, a `None` format, or an agent
/// view — the agent's wear makes its answers a per-overlay function the
/// base epoch does not observe). The serve-early opt-in needs no key leg
/// (#4297): the marked answer never reaches the cache — the early group
/// returns before the cache is consulted, and the only path that stores is
/// the full one, whose answers are unmarked (the marker rides the drain,
/// not the request) — so a flagged ask that took the full turn keys
/// exactly like a plain one and shares its cached bytes.
fn answer_key(context: ContextId, request: &Request) -> Option<AnswerKey> {
    let Request::Analyze {
        targets,
        format: Some(format),
        agent: None,
        ..
    } = request
    else {
        return None;
    };
    let mut legs: Vec<(u8, &std::ffi::OsStr)> = targets
        .iter()
        .map(|target| match target {
            dartq_commands::analyze::Target::Dir(path) => (0, path.as_os_str()),
            dartq_commands::analyze::Target::File(path) => (1, path.as_os_str()),
        })
        .collect();
    legs.sort();
    legs.dedup();
    let mut spelled = Vec::new();
    for (tag, path) in legs {
        spelled.push(tag);
        spelled.extend_from_slice(path.as_encoded_bytes());
        spelled.push(0);
    }
    Some((context, spelled, *format))
}

/// One cached rendered answer (#4240, bytes-served since #4258): the
/// answer's serialized wire bytes beside the epoch it was computed under.
/// The serialized length — `wire.len()`, measured once at insert — is the
/// byte-budget unit; the payload is exactly the bytes the answering turn
/// serialized, so a hit re-serves them verbatim (no value materialized, no
/// re-serialization) and byte identity holds by construction.
struct CachedAnswer {
    epoch: u64,
    wire: std::sync::Arc<[u8]>,
}

/// The rendered-answer LRU (#4240): whole serialized answers per
/// [`AnswerKey`] shape, most recently used last, bounded on entries and on
/// total bytes so a client that cycles target sets cannot grow the
/// resident set without bound. The session's epoch is the validator: a
/// bump drops the cache wholesale (see [`Session::invalidate_answers`]),
/// and an entry whose epoch somehow lags never serves.
#[derive(Default)]
struct AnswerCache {
    entries: std::collections::VecDeque<(AnswerKey, CachedAnswer)>,
    bytes_total: usize,
}

impl AnswerCache {
    /// The most target shapes cached at once.
    const CAP: usize = 8;
    /// The most answer bytes cached across all entries (64 MiB — the
    /// oracle JSON envelope over a monorepo sits around 16 MiB).
    const BYTES_CAP: usize = 64 << 20;

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes_total = 0;
    }

    fn get(&mut self, key: &AnswerKey) -> Option<&CachedAnswer> {
        let index = self.entries.iter().position(|(shape, _)| shape == key)?;
        let entry = self.entries.remove(index).expect("positioned");
        self.entries.push_back(entry);
        Some(&self.entries.back().expect("just pushed").1)
    }

    fn insert(&mut self, key: AnswerKey, answer: CachedAnswer) {
        if let Some(index) = self.entries.iter().position(|(shape, _)| *shape == key) {
            self.bytes_total -= self.entries[index].1.wire.len();
            self.entries.remove(index);
        }
        // An answer that alone exceeds the byte cap is not cacheable: it
        // ships this turn, never stores.
        if answer.wire.len() > Self::BYTES_CAP {
            return;
        }
        while self.entries.len() >= Self::CAP
            || self.bytes_total + answer.wire.len() > Self::BYTES_CAP
        {
            if let Some((_, evicted)) = self.entries.pop_front() {
                self.bytes_total -= evicted.wire.len();
            } else {
                break;
            }
        }
        self.bytes_total += answer.wire.len();
        self.entries.push_back((key, answer));
    }
}

/// A queued read task and the requests waiting on its answer. Reads coalesce
/// per context: one analysis of that context's engine serves every attached
/// request plus (on the default context) the publish diff. `tier` is the
/// queued task's precedence, remembered so a cancel re-stamp keeps it.
struct PendingRead {
    /// The context whose engine the task analyzes.
    context: ContextId,
    /// The scheduler task's cookie (the drain report names tasks by it).
    cookie: u64,
    requests: Vec<(RequestId, Request)>,
    tier: Tier,
}

/// The plugin-dispatch work one `dartq/fix`/`dartq/assists` request staged:
/// the wire parameters, paths already resolved against the workspace root.
#[derive(Debug)]
pub(crate) enum FixJob {
    /// The patch documents over the requested paths (the built-in
    /// lint rows, the semantic pass's rows, and the hosts' proposals),
    /// selected to the request's candidate role.
    Fix {
        paths: Vec<PathBuf>,
        verbosity: Verbosity,
        role: dartq_commands::fix::FixRole,
    },
    /// The hosts' location-directed proposals for one file.
    Assists {
        path: PathBuf,
        offset: u64,
        length: u64,
        verbosity: Verbosity,
    },
    /// Test-only (the #947 F5 containment pin): a job that panics inside
    /// the worker. A panicking job cannot be conjured deterministically
    /// from RPC input, and the probe's thread-local trigger seams cannot
    /// reach a worker thread — the job payload itself is the deterministic,
    /// race-free seam.
    #[cfg(test)]
    Panics,
}

impl FixJob {
    /// The wire method the job answers (the progress notice names it).
    fn method(&self) -> &'static str {
        match self {
            Self::Fix { .. } => "dartq/fix",
            Self::Assists { .. } => "dartq/assists",
            #[cfg(test)]
            Self::Panics => "dartq/fix",
        }
    }
}

/// One staged fix job: one request per task (the jobs share no work to
/// coalesce), executed off the main loop at its drain.
struct PendingFix {
    id: RequestId,
    job: FixJob,
    /// The scheduler task's cookie (the drain report names tasks by it).
    cookie: u64,
}

/// A fix dispatch in flight on its worker thread. The slot stays occupied
/// until the worker's completion mail lands — even past the budget (the
/// `expired` answer went out, but the host set is still owned by the
/// worker, so the next dispatch must wait for it) — which is what keeps
/// the hosts a single exclusive surface.
struct FixRun {
    id: RequestId,
    deadline: Instant,
    /// Set once the budget expiry answered; the late completion is then
    /// discarded (no second answer for one request id).
    expired: bool,
    /// Set by a `dartq/cancel` while the dispatch ran: the worker cannot
    /// be stopped (it owns the host set), so the late completion drops and
    /// the id answers `Cancelled` at the next drain.
    cancelled: bool,
}

/// The worker's completion mail: the host set returns with the outcome.
pub(crate) struct FixMail {
    hosts: PluginHosts,
    outcome: Result<serde_json::Value, SessionError>,
}

/// Test-only one-shot trigger for the answer-worker join degrade pin: a
/// spawned worker's panic must escape the per-answer guard to exercise the
/// `join` degrade, which no RPC input can conjure deterministically. Arms
/// record the session thread's id; only a spawned answer worker of the
/// armed group consumes the trigger — the session thread's own drain loop
/// must never fire it (the panic would propagate at the group boundary
/// instead of exercising the join), and a sibling group's workers must
/// never steal it. The armed group's shape is pinned by the fan-out: its
/// serving thread leaves the job queue to the spawned workers, so the armed
/// job cannot be drained on the serving thread before any worker starts.
/// Compiled out outside `cfg(test)`.
#[cfg(test)]
mod answer_worker_panic_probe {
    use std::sync::Mutex;
    use std::thread::ThreadId;

    /// `Some` while armed, holding the arming (session) thread's id.
    static ARMED: Mutex<Option<ThreadId>> = Mutex::new(None);

    /// Arms one spawned answer worker to panic on its next received job.
    pub(super) fn arm() {
        *ARMED.lock().expect("live probe mutex") = Some(std::thread::current().id());
    }

    /// Disarms without firing: a turn that starved the armed worker must
    /// not leak the trigger into a later turn's answer fan-out.
    pub(super) fn disarm() {
        *ARMED.lock().expect("live probe mutex") = None;
    }

    /// True when the calling thread armed the trigger: the answer fan-out
    /// running on this thread is the armed group, whose workers are the
    /// trigger's only consumers (see the module's contract).
    pub(super) fn armed_on_current_thread() -> bool {
        ARMED
            .lock()
            .expect("live probe mutex")
            .is_some_and(|owner| owner == std::thread::current().id())
    }

    /// Fires (and consumes) on a spawned answer worker of the armed group
    /// only — a worker thread, never the arming thread.
    pub(super) fn take() -> bool {
        let mut armed = ARMED.lock().expect("live probe mutex");
        match *armed {
            Some(owner) if owner != std::thread::current().id() => {
                *armed = None;
                true
            }
            _ => false,
        }
    }
}

/// The worker-side execution of one fix job — the same faces the intake
/// dispatch ran inline before the staging moved them off the main loop.
/// `sdk` is the session's resolved SDK root, backing the fix and assists
/// faces' semantic engine pass.
fn run_fix_job(
    job: FixJob,
    hosts: &mut PluginHosts,
    sdk: &Path,
) -> Result<serde_json::Value, SessionError> {
    match job {
        #[cfg(test)]
        FixJob::Panics => panic!("test-armed fix panic"),
        FixJob::Fix {
            paths,
            verbosity,
            role,
        } => commands::fix_answer(&paths, verbosity, role, hosts, sdk),
        FixJob::Assists {
            path,
            offset,
            length,
            verbosity,
        } => fix::assists(&path, offset, length, hosts, Some(sdk))
            .map(|answer| fix::assists_json(&answer, verbosity))
            .map_err(|error| match error {
                DiscoverError::Missing(path) => {
                    SessionError::InvalidParams(format!("Directory or file doesn't exist: {path}"))
                }
                DiscoverError::Io(io) => SessionError::Io(io),
            }),
    }
}

/// The fix worker's body (#947 F5): the job runs inside the same
/// panic-boundary contract as every engine call — a panic answers an
/// internal error and is logged, never kills the thread with the dispatch
/// slot occupied and the host set unmailed. The completion mail goes out in
/// every case, so the slot frees and the hosts come home (ownership of
/// `hosts` stays outside the guarded closure — only its `&mut` borrows in —
/// so even a panic cannot lose the set; a panicking set is torn down
/// kill-only by its `Drop` on the mail's eventual consumption). The mailbox
/// is bounded (`MAX_QUEUED_FIX_MAILS`) and the send waits for capacity
/// rather than dropping the mail — a dropped mail would strand the dispatch
/// slot and the host set forever — and the wait is backed by the main
/// loop's guaranteed per-turn drain; only a disconnected receiver (the
/// session is gone) discards the mail. `sdk` is the session's resolved SDK
/// root (the semantic pass's engine assembly).
#[expect(clippy::needless_pass_by_value)] // the spawned worker owns its config; the body only reads it
fn fix_worker_body(job: FixJob, mut hosts: PluginHosts, done: &Sender<FixMail>, sdk: PathBuf) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_fix_job(job, &mut hosts, &sdk)
    }))
    .unwrap_or_else(|_| {
        eprintln!("dartq-daemon: fix worker panicked; the dispatch answers internal error");
        Err(SessionError::Internal("the fix dispatch panicked".into()))
    });
    let _ = done.send(FixMail { hosts, outcome });
}

/// The workspace root's non-`.dart` context inputs, in that fixed order:
/// the package manifest, the resolved package graph, the analysis
/// options — the reload surface. The single spelling for every face that
/// reads them from the session's workspace root: `config_input_stamps`
/// below (the advisory re-evaluation's stamps) and the watch face's
/// `is_config_input` (the intake's routing of a move to the context
/// refresh) both drive off this one list, so a fourth input moves every
/// face at once.
pub(crate) const CONFIG_INPUTS: [&str; 3] = [
    "pubspec.yaml",
    ".dart_tool/package_config.json",
    "analysis_options.yaml",
];

/// The workspace root's three config-input stamps — pubspec, package
/// config, analysis options — in that fixed order. A missing file stamps
/// `None`, so its (re)creation counts as a move.
fn config_input_stamps(root: &Path) -> [Option<(SystemTime, u64)>; 3] {
    std::array::from_fn(|index| {
        let meta = fs::metadata(root.join(CONFIG_INPUTS[index])).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    })
}

/// The wire form of a request id (the progress notice carries it, so a
/// client can match the notice to its request).
fn id_value(id: &RequestId) -> serde_json::Value {
    match id {
        RequestId::Num(number) => json!(number),
        RequestId::Str(text) => json!(text),
    }
}

/// Debounced snapshot persistence state: dirty since the last overlay apply,
/// the instant that apply settled, and the store to save into.
struct SnapshotSink {
    store: Option<SnapshotStore>,
    dirty: bool,
    last_apply: Option<Instant>,
}

impl SnapshotSink {
    fn note_apply(&mut self) {
        self.dirty = true;
        self.last_apply = Some(Instant::now());
    }

    /// When the pending save comes due (`last_apply + window`); `None` when
    /// the sink is clean, meaning the main loop's receive may block
    /// indefinitely. `dirty` implies `last_apply` — both are set together
    /// by [`Self::note_apply`] — so this is the single source of truth for
    /// the window math, shared by the idle receive bound and `flush_if_due`.
    fn deadline(&self) -> Option<Instant> {
        self.last_apply
            .filter(|_| self.dirty)
            .map(|at| at + SNAPSHOT_DEBOUNCE)
    }

    /// Saves when the debounce window has elapsed since the last apply;
    /// true when a save was attempted.
    fn flush_if_due(&mut self, now: Instant) -> bool {
        match self.deadline() {
            Some(deadline) if now >= deadline => {
                self.flush();
                true
            }
            _ => false,
        }
    }

    fn flush(&mut self) {
        self.dirty = false;
        #[cfg(test)]
        crate::probe::count_flush();
    }
}

/// The daemon's analysis state: the runtime with the default context plus
/// every declared one, open (overlay) documents, the per-agent overlay
/// views, the last published diagnostics per file, the delta cursor, the
/// staged-but-undrained task set, and the snapshot sink.
pub struct Session {
    runtime: Runtime,
    /// Context routing: tag → context id. The tagless default
    /// context is [`Session::default_context`]; a tag naming an equal
    /// configuration shares its context.
    contexts: FxHashMap<String, ContextId>,
    /// The tagless default context: the client-edit view and the
    /// publish-diff source. Every session has exactly one.
    default_context: ContextId,
    /// The distinct open context ids (default first) — the base-write
    /// fan-out and the per-context snapshot walks. Contexts never close in
    /// a session, so this stays valid for its life.
    context_ids: Vec<ContextId>,
    /// The workspace root the contexts were assembled from (relative
    /// `dartq/*` request paths resolve against it).
    workspace_root: PathBuf,
    /// The resolved SDK root of the default context — `dartq/explain`'s
    /// default when its request omits `sdk` (the default context is what
    /// the session publishes against, so the report must come from the
    /// same one).
    sdk_root: PathBuf,
    next_cookie: u64,
    /// Baseline for publish diffing: a push only goes out when a file's
    /// diagnostic set differs from what was last published for it.
    published: FxHashMap<dartq_diagnostics::FileId, Vec<wire::Diagnostic>>,
    /// The workspace assembly's stale-config advisory (#741), tracked for
    /// the session's lifetime. Evaluated once at the shell edge's assembly,
    /// then re-evaluated only by the config-input watch sweep
    /// ([`Self::refresh_workspace_advisory`]): the watched inputs are
    /// exactly the files the verdict reads, so a mid-session `dart pub get`
    /// heals (or re-arms) it, while source edits cannot move it — the
    /// config is not an engine file (no cycle reconciles it away) and its
    /// inputs are not source bytes. The advisory rides the publish channel
    /// alone (#2657): the push at session start exactly once
    /// (`advisory_pushed`) plus one replacement push per healed verdict
    /// change (`advisory_republish`), never part of the per-file diff
    /// baseline, and never a row of the `dartq/analyze` machine pull (the
    /// CLI prints it on the human stream; the pull is the CLI's document).
    workspace_advisory: Option<WorkspaceAdvisory>,
    /// The session-start advisory push's exactly-once guard (#741): set
    /// when the first drain has led its publishes with the advisory.
    advisory_pushed: bool,
    /// A healed verdict's one deferred push: the replacement row, or the
    /// empty set that retracts a cleared advisory at its previous anchor.
    /// Staged only by [`Self::refresh_workspace_advisory`] after the
    /// session-start push has fired; drained by the next [`Self::service`].
    advisory_republish: Option<Publish>,
    /// Live span-capacity rejections (#1549): path → the rejected content's
    /// byte size — the dedupe state behind the rejection advisories, the
    /// publish-channel sibling of the workspace advisory above. The engine
    /// re-fires `SourceRejected` on every oversized sync of the same bytes,
    /// so the map is the throttle: a repeat at the same size stages nothing,
    /// a size change re-announces, and a healed write retracts with the
    /// empty set ([`Self::clear_rejection`] — diagnostics replace per URI,
    /// so the empty set is the clear). Bounded: an entry lives only while
    /// the file stays rejected.
    rejected: FxHashMap<PathBuf, u64>,
    /// Rejection advisory pushes staged by the drain's apply paths, drained
    /// into the same turn's publishes: the events fire only inside
    /// [`Self::service`], so the stage never outlives it.
    rejected_pushes: Vec<Publish>,
    /// Per-agent overlay views, keyed by `agent_id`. Bounded:
    /// cleared on `overlay.clear`/session end, capped at `MAX_AGENTS`.
    agents: FxHashMap<String, AgentOverlay>,
    /// Paths currently deviating from ONE context's base view, with that
    /// context and the base content to restore. Within-turn scratch only:
    /// every drain ends by restoring the base view, so between turns this
    /// is empty and wear-time captures read a base-resident engine.
    worn: Option<(ContextId, Vec<(PathBuf, WornBase)>)>,
    /// The delta cursor: monotonic per session, bumped once per
    /// applied content change.
    cursor: u64,
    /// Each explicitly-written path's last-change cursor (base view).
    /// Bounded by [`MAX_DELTA_PATHS`] — past it the oldest cursors evict
    /// and the delta contract sends pre-eviction clients to a re-sync
    /// (#947 F8).
    changed: FxHashMap<PathBuf, u64>,
    /// The warm-turn answer cache's epoch (#4240): bumped — with the cache
    /// dropped — at every state change the analysis a cached answer froze
    /// would observe: an applied write, a workspace refresh that reloaded
    /// or removed anything (or failed to look), a changed workspace
    /// advisory, and a universe rebuild. A turn whose epoch matches served
    /// the same rendered bytes the full path would recompute.
    answer_epoch: u64,
    /// The rendered `dartq/analyze` answers of quiet turns (#4240): the
    /// whole answer value per (context, targets, format) shape, LRU-bounded
    /// on entries and bytes — a warm turn re-renders nothing when nothing
    /// changed, skipping the engine turn (the whole-library replay
    /// revalidation) entirely.
    answers: AnswerCache,
    /// A base write applied this session whose publish diff has not drained
    /// yet: forces the default context's base analysis even when only
    /// context-tagged or agent requests ride the read, so the diff still
    /// goes out.
    publishes_due: bool,
    /// The contexts whose workspace has settled (#4268): a context enters
    /// after one completed untargeted analysis — every live library's rows
    /// are current — and the whole set empties whenever content moved
    /// underneath the standing rows (an applied write, a refresh pass that
    /// reloaded or removed a file, a universe rebuild, the startup walk),
    /// the events one full turn is needed to absorb. A serve-early ask is
    /// eligible only for a context that is absent here: once settled, the
    /// plain answer is the correct (and cheapest) one, so the opt-in
    /// degrades to the default face with no marker.
    settled: FxHashSet<ContextId>,
    /// The settle a serve-early turn owes (#4297): a context whose early
    /// answer skipped the full turn. The next read on that context runs the
    /// owed full turn — the requests that landed on the read answer from it,
    /// unmarked, and the context settles — regardless of the context's
    /// publish duty (a declared fork owes its settle exactly like the
    /// default context). The debt is state, not a queued read's shape:
    /// continuous intake attaches asks to the queued read, so a
    /// request-carrying read can no longer announce "this is the settle
    /// turn" on its own. Only the early path inserts; [`Session::read_turn`]
    /// drains it.
    settle_owed: FxHashSet<ContextId>,
    /// Whether any context has walked its workspace yet (#2591's lazy
    /// boot): the walk runs on the first drain staging engine work, not
    /// at startup — see [`Session::refresh_workspace_state`].
    discovered: bool,
    /// The config inputs' disk stamps at the last advisory evaluation
    /// (#2596): a moved stamp on an engine-work drain re-evaluates the
    /// workspace advisory (a mid-session `pub get` heals its verdict).
    config_stamps: [Option<(SystemTime, u64)>; 3],
    /// The session-side `dartq.yaml` restart advisory (#4106): the run
    /// loop arms it when no watch thread owns the advisory (the serve
    /// face, and a watch-less daemon); the `--watch` face's thread
    /// carries its own, so this stays `None` there. Ticked once per
    /// engine-work drain beside the stamps check — stderr only.
    config_advisory: Option<crate::watch::ConfigWatch>,
    /// The universe stamp (#2675): the package config the analysis
    /// universe was assembled from and the on-disk bytes it was read at.
    /// Re-noted by the config-input watch's universe rebuild (including
    /// the content-neutral arm — a `pub get` rewriting identical bytes
    /// moves the stamp without moving the universe), and carried by the
    /// routed answer so a caller can verify it against the disk.
    package_stamp: Option<commands::PackageStamp>,
    /// The shell's runtime knobs the universe rebuild re-arms on a
    /// re-opened default context (#2675): the per-context memory budget
    /// and the L3 content-store cap. The trace sink cannot travel — one
    /// sink is one writer and the engine consumed it — so a rebuild
    /// logs (`context_traced`) and continues untraced.
    context_memory_limit_mib: u64,
    context_content_store_limit: Option<u64>,
    context_traced: bool,
    /// The session-wide serve-early opt-in (#4268), copied from
    /// [`SessionRuntime::serve_early`] at assembly: `true` ORs into every
    /// `dartq/analyze` request's `serve_early` flag at intake, so the
    /// whole session answers per-file asks before the workspace settles.
    serve_early: bool,
    /// Whether the refresh walk's live-path skip has been reported (#2596)
    /// — the once-per-session stderr line for paths the ceiling refused.
    refresh_skip_reported: bool,
    /// The session symbol table.
    symbols: commands::SymbolTable,
    /// The per-file lint-row memo (#772): rows keyed by content, features,
    /// enable set, package facts, and path, so a quiet turn's lint stage
    /// answers unchanged files from memory and only parses the turn's
    /// dirty set. One per session is sound: `ContentId` is the global
    /// blake3-128 content hash, not per-context sequential, and every
    /// other row input folds into the key — contexts cannot alias.
    lint_memo: dartq_commands::lints::LintMemo,
    /// Shared-store contents at the last overlay-store sweep (the GC
    /// watermark).
    gc_watermark: usize,
    /// Content bytes stored since the last overlay-store sweep — the byte
    /// half of the GC watermark pair (#947 F7): an upper bound on the
    /// store's inflow (identical-content rewrites dedupe, so the true
    /// growth is never larger), reset when the sweep runs.
    gc_bytes_since_sweep: u64,
    /// The byte watermark the sweep fires at ([`GC_BYTES_SINCE_SWEEP`]; the
    /// GC test shrinks it).
    gc_byte_limit: u64,
    /// The delta cursor table's cap ([`MAX_DELTA_PATHS`]; the F8 tests
    /// shrink it).
    delta_path_cap: usize,
    /// The live-path ceiling's effective bound
    /// ([`SESSION_MAX_LIVE_PATHS`]; the ceiling tests shrink it) — the
    /// `delta_path_cap` seam's twin.
    live_path_cap: usize,
    /// The live-path ceiling's one-time degrade row: the first tripped
    /// admission records the `ResidencyDegradeLog` row naming the ceiling;
    /// later refusals answer the wire error without re-recording. The
    /// session flag is the once-only guard — the engine log's (file, face)
    /// dedup could not hold across batches, each anchoring at a different
    /// refused path.
    ceiling_reported: bool,
    /// Staged overlay mutations riding the queued write task (empty ⇔ no
    /// write task queued — the two change together).
    staged: Vec<OverlayChange>,
    /// The queued write task's cookie.
    write: Option<u64>,
    /// Queued read tasks, one per context at most (reads coalesce per
    /// context).
    reads: Vec<PendingRead>,
    /// The `Tier::Background` warm tasks in flight: scheduler cookie →
    /// context. A context carries at most one queued warm task; the
    /// drain arm removes its cookie on execution, and the post-drain
    /// sweep drops cookies a stale drop stranded (an epoch bump voids a
    /// queued warm task exactly like any other). Warm tasks are the
    /// engine's `parallel_prime_caches` lane (#2739): they step
    /// [`Engine::warm_step`] once per drain at the lowest tier, behind
    /// every write and read.
    warm_cookies: FxHashMap<u64, ContextId>,
    /// The warm lane's self-wake: while any context has warm work armed
    /// or a warm task queued, the main loop bounds its idle receive by
    /// this, so an idle daemon keeps stepping the lane — the
    /// [`Self::publish_retry`] deadline's posture, timer-free. `None`
    /// when nothing is warm-pending.
    warm_next: Option<Instant>,
    /// Requests cancelled while queued, answered cancelled at the drain.
    cancelled: Vec<RequestId>,
    /// The plugin set: discovered under the
    /// workspace's `plugins/` convention at assembly and spawned eagerly
    /// (the handshake completes before the first turn). Empty when the
    /// workspace declares none — the per-cycle weave skips its drain
    /// budget with it.
    plugins: PluginSet,
    /// The repeat-offender ladder (#690): panics on the plugin-bearing
    /// group — the default context's base view, the only analysis a
    /// plugin's rows ride — counted toward `PLUGIN_PANIC_LIMIT`. The
    /// group-level containment bounds each panic to its own group; this
    /// ladder is the session-level answer to one that keeps coming back.
    plugin_path_panics: u32,
    /// The contained-panic publish fallback (#1310): the one-shot deadline
    /// of the deferred retry turn scheduled after a base-analysis panic
    /// left the publish diff undrained. Only ever pending while
    /// `publishes_due` holds — every path that clears the diff clears this
    /// with it. `None` when nothing is deferred, so the quiet loop's
    /// receive is only bounded while a retry is actually scheduled.
    publish_retry: Option<Instant>,
    /// The fallback's stop: a fired retry whose analysis was contained
    /// again sets it, and self-driven retries stay off until the next
    /// applied write (a content change) lifts it — a deterministically
    /// panicking corpus must not churn unbounded re-analyses.
    publish_retry_blocked: bool,
    /// Paths whose content an applied write changed and that the publish
    /// plan must still reconsider: a never-published file whose fresh rows
    /// are empty falls outside both planner inputs (diagnosed rows, a
    /// non-empty vanishing baseline), so without this set its one push —
    /// the applied write's client-visible anchor — never goes out and the
    /// client is left with a permanently unpublished file. Drained by the
    /// plan; a contained turn keeps it pending, and the retry ladder (or
    /// the next drain) drains it with the deferred diff.
    publish_force: Vec<PathBuf>,
    /// The `dartq/fix`/`dartq/assists` host set: `None` until the first fix
    /// worker launches it inside its thread (a session that never fixes
    /// never pays the spawn handshakes, and the main loop never pays them
    /// at all). The set travels into the worker at dispatch and returns
    /// through the completion mail, so it stays one exclusive surface.
    fix_hosts: Option<PluginHosts>,
    /// The parsed pub resolution and its directory, captured at assembly:
    /// the plugin faces' pub-native discovery source, shared with the fix
    /// worker thread (one `Arc`, never re-read from disk — the fix face must
    /// resolve against the same resolution the analysis runs on).
    pub_config: Arc<PackageConfig>,
    config_dir: PathBuf,
    /// Staged fix jobs waiting for their drain (one task per request, on
    /// the default context's epoch).
    fixes: Vec<PendingFix>,
    /// The fix dispatch currently running on its worker thread, if any.
    /// One at a time — the host set is one exclusive request surface.
    fix_running: Option<FixRun>,
    /// The fix workers' completion channel. The session owns both ends:
    /// workers get sender clones, the drain collects mails, and the main
    /// loop selects on the receiver so a completion wakes it like intake
    /// (a quiet client still gets its fix answer). Bounded at
    /// `MAX_QUEUED_FIX_MAILS`: one in-flight mail is the structural
    /// ceiling (one dispatch slot, freed by the mail's consumption).
    fix_done: (Sender<FixMail>, Receiver<FixMail>),
    /// The dispatch budget (`FIX_TIME_BUDGET`; test seam overrides it).
    fix_budget: Duration,
    /// The `dartq/debug/*` faces' session registry (launch/attach
    /// debugging lives outside the analysis engine). The manager moves
    /// onto the debug worker ([`Self::debug_request`]'s dispatch) at
    /// the first debug request and this field stays empty afterwards;
    /// dropped sessions tear themselves down on the worker.
    debug: crate::debug::DebugManager,
    /// The debug registry's live-session counter — the other handle of
    /// the arc the [`Self::debug`] manager keeps in sync, wherever the
    /// manager currently lives (#2619: the serve loop's idle probe and
    /// the shutdown wait window size).
    debug_live: Arc<std::sync::atomic::AtomicUsize>,
    /// The debug worker's dispatch handles once the worker exists: the
    /// request sender (dies with the session, ending the worker) and
    /// the completion channel the main loop selects on (#2587 — a
    /// stuck debug op must never hold the loop).
    debug_dispatch: Option<crate::debug::DebugDispatch>,
    /// The `dartq/test/*` faces' run registry (test orchestration lives
    /// outside the analysis engine; the server answers those methods at
    /// intake against this field). Empty until a client submits a run;
    /// completed runs stay queryable until the session drops.
    test: crate::test::TestManager,
    /// The shared mapped-content pool — `Some` only under
    /// [`SessionRuntime::pooled_mapped_store`]: every context's content
    /// store was rebound to it at assembly. Kept as the session's handle
    /// for the residency probes ([`Self::shared_store_mapped_bytes`]).
    mapped_pool: Option<dartq_engine::MappedContentPool>,
    /// The quit ladder's engine-side cell (#2729): every analysis this
    /// session runs passes this token, so a flip mid-turn stops the
    /// in-flight recompute at its next checkpoint instead of waiting
    /// out the turn. Per-session, never re-armed: the flip means the
    /// session is ending — every exit path funnels into the shutdown
    /// ladder, after which no further analysis ever runs. A session
    /// nobody binds a flag to keeps an uncancellable token — the same
    /// `default()` posture the token type documents.
    quit: CancellationToken,
    snapshot: SnapshotSink,
}

/// The default snapshot store, opened with the accelerator posture: a
/// missing cache root only means no persistence, never a failed session.
fn default_store() -> Option<SnapshotStore> {
    match SnapshotStore::open(SnapshotConfig::default()) {
        Ok(store) => Some(store),
        Err(error) => {
            eprintln!("dartq-daemon: snapshot store unavailable: {error}");
            None
        }
    }
}

impl Session {
    /// Assembles the default context from the pre-validated configuration
    /// (the CLI owns SDK and workspace discovery; the daemon is shell only)
    /// and opens the XDG-rooted snapshot store. A missing cache root only
    /// means no persistence (accelerator semantics), never a failed session.
    /// `workspace_advisory` is the assembly's one stale-config advisory (#741);
    /// when present, the session's first drain leads its publishes with the
    /// advisory push; the `dartq/analyze` pull never carries the row (#2657
    /// — the CLI's own document answers the pull). The verdict is stable
    /// across source edits; the config-input watch sweep is the only
    /// mid-session re-evaluation (`Self::refresh_workspace_advisory`).
    ///
    /// # Errors
    ///
    /// [`EngineError::PackageConfig`] when the config cannot back the
    /// URI-resolution table.
    pub fn new(
        config: EngineConfig,
        workspace_advisory: Option<WorkspaceAdvisory>,
    ) -> Result<Self, EngineError> {
        Self::assemble(
            config,
            Vec::new(),
            default_store(),
            workspace_advisory,
            SessionRuntime::default(),
        )
    }

    /// [`Session::new`] with an explicit snapshot store (tests pin a
    /// throwaway root).
    ///
    /// # Errors
    ///
    /// [`EngineError::PackageConfig`] when the config cannot back the
    /// URI-resolution table.
    pub fn with_store(
        config: EngineConfig,
        store: SnapshotStore,
        workspace_advisory: Option<WorkspaceAdvisory>,
    ) -> Result<Self, EngineError> {
        Self::assemble(
            config,
            Vec::new(),
            Some(store),
            workspace_advisory,
            SessionRuntime::default(),
        )
    }

    /// [`Session::new`] plus declared contexts: `extra` names one context
    /// each — a `dartq.yaml` `contexts` row assembled at the shell edge,
    /// its per-context fork dimensions (SDK, target, declared variables)
    /// already in the config. Under the default
    /// [`SessionRuntime::pooled_mapped_store`] posture, assembly rebinds
    /// every context's store — base and declared alike — to
    /// [`dartq_engine::pooled_mmap_store`] over one session-internal
    /// [`dartq_engine::MappedContentPool`]: each distinct content lands
    /// once across the session's contexts (standalone stores would
    /// multiply content per context), and caller-built stores are not
    /// consumed — the pool's residency is the introspection face
    /// ([`Session::shared_store_bytes`],
    /// [`Session::shared_store_mapped_bytes`],
    /// [`Session::shared_store_contents`]).
    /// A request routes to a context by its `context` tag; the tagless
    /// default stays the base context. Equal configurations dedup to one
    /// runtime context — two tags may share one id, and a repeated
    /// tag re-points at its later config. Results differ from the default
    /// exactly along the fork dimensions: an SDK, target, or declared
    /// variable that changes resolution changes that context's diagnostics
    /// (content itself is shared — a base write fans out to every
    /// context).
    ///
    /// `store` and `workspace_advisory` are the shell edge's own
    /// resolutions, forwarded as-is: the multi-context shell face (the CLI
    /// daemon shell's dartq.yaml assembly, #1086) resolves both at its
    /// edge — `store: None` opens the default store with
    /// [`Session::new`]'s accelerator posture (a missing cache root only
    /// means no persistence, never a failed session; `Some` pins a
    /// throwaway root — the tests' shape), and the advisory is the shell's
    /// single-config workspace resolution (#741). The session-start push
    /// (the exactly-once guard in [`Session::service`]) is the default
    /// view's row and stays one per session; every `dartq/analyze` pull
    /// leads with the advisory row's current verdict, which only the
    /// config-input watch sweep re-evaluates
    /// (`Session::refresh_workspace_advisory`).
    ///
    /// # Errors
    ///
    /// [`EngineError::PackageConfig`] when any config cannot back the
    /// URI-resolution table.
    pub fn with_contexts<I>(
        config: EngineConfig,
        extra: I,
        store: Option<SnapshotStore>,
        workspace_advisory: Option<WorkspaceAdvisory>,
    ) -> Result<Self, EngineError>
    where
        I: IntoIterator<Item = (String, EngineConfig)>,
    {
        Self::with_runtime(
            config,
            extra,
            store,
            workspace_advisory,
            SessionRuntime::default(),
        )
    }

    /// [`Session::with_contexts`] with the shell edge's runtime arming
    /// (#1088): `session_runtime` replaces the standing posture — the
    /// memory budget every context arms, the trace sink for the
    /// default context, and the L3 content-store cap every context
    /// arms.
    ///
    /// # Errors
    ///
    /// [`EngineError::PackageConfig`] when any config cannot back the
    /// URI-resolution table.
    pub fn with_runtime<I>(
        config: EngineConfig,
        extra: I,
        store: Option<SnapshotStore>,
        workspace_advisory: Option<WorkspaceAdvisory>,
        session_runtime: SessionRuntime,
    ) -> Result<Self, EngineError>
    where
        I: IntoIterator<Item = (String, EngineConfig)>,
    {
        Self::assemble(
            config,
            extra.into_iter().collect(),
            store.or_else(default_store),
            workspace_advisory,
            session_runtime,
        )
    }

    #[expect(clippy::too_many_lines)] // one-pass assembly wires every context, the store, and the runtime knobs
    fn assemble(
        mut config: EngineConfig,
        mut extra: Vec<(String, EngineConfig)>,
        store: Option<SnapshotStore>,
        workspace_advisory: Option<WorkspaceAdvisory>,
        session_runtime: SessionRuntime,
    ) -> Result<Self, EngineError> {
        let mut runtime = Runtime::new();
        // The default shared mapped-store posture (#1842): every context's
        // content store is rebound to `pooled_mmap_store` over ONE pool, so
        // each distinct content lands once across the session's contexts
        // and canonical file text stays on evictable page-cache mappings
        // (the Arc content-identity contract of the pooled store, backed by
        // mappings instead of the anonymous heap). Opting out
        // (`pooled_mapped_store: false`) keeps the caller-built stores
        // untouched — the A/B posture for the store decomposition
        // comparison.
        let mapped_pool = session_runtime.pooled_mapped_store.then(|| {
            let pool = dartq_engine::MappedContentPool::new();
            config.store = dartq_engine::pooled_mmap_store(&pool);
            for (_, engine) in &mut extra {
                engine.store = dartq_engine::pooled_mmap_store(&pool);
            }
            pool
        });
        // The rebuild recipe (#2675): the shell's runtime knobs, captured
        // before the trace sink moves into the default context — the
        // config-input watch's universe rebuild re-arms them on a
        // re-opened context (the trace sink itself cannot travel: one
        // sink is one writer, and the engine consumed it). The rebuild
        // arms the SAME values the first assembly did, the L3 cap
        // included: a session whose spawn armed the run cache must never
        // silently drop it across a universe rebuild (#4210).
        let (context_memory_limit_mib, context_content_store_limit, context_traced) = (
            session_runtime.memory_limit_mib,
            session_runtime.content_store_limit,
            session_runtime.trace.is_some(),
        );
        // The contexts' workspace root (`config_dir` = root/.dart_tool) and
        // the default context's resolved SDK root; both captured before the
        // config moves into the context.
        let workspace_root = config
            .config_dir
            .parent()
            .map_or_else(Default::default, Path::to_path_buf);
        let sdk_root = config.sdk.dart_sdk_root().to_path_buf();
        // The parsed pub resolution the plugin face's pub-native discovery
        // resolves the analysis_options `plugins:` declarations against —
        // captured before the config moves into the context.
        let pub_config = config.pub_config.clone();
        let config_dir = config.config_dir.clone();
        // Opens one context and warm-starts it before its first apply: the
        // context's own header (`snapshot_header` reads the context's own
        // target / declared variables / options — the salt's dimensions, so
        // forked contexts can never match another's generation) keys the
        // store load, and the staged facts feed the first apply. A missing
        // or mismatched generation is a cold start (accelerator semantics),
        // never an error.
        let open =
            |runtime: &mut Runtime, engine: EngineConfig| -> Result<ContextId, EngineError> {
                let id = runtime.open_context(ContextConfig { engine, flags: 0 })?;
                // Invariant: the id came from `open_context` above, so the lookup cannot miss.
                let engine = runtime
                    .context_state_mut(id)
                    .expect("the context opened above");
                // The per-runtime budget: every context arms
                // the ladder at the shell's limit; a limit that never
                // bites is indistinguishable from an unlimited run beyond
                // one `Option` test per boundary.
                engine.set_memory_limit(Some(context_memory_limit_mib));
                // The L3 store arms when the shell passes a cap — the
                // rebuild re-arms the same value. An unwritable store
                // warns and leaves the engine unarmed — the cache is an
                // accelerator, never a dependency; no home directory
                // stays silently unarmed.
                if let Some(size_limit) = context_content_store_limit
                    && let Some(root) = dartq_engine::store::default_root()
                {
                    let store_config = dartq_engine::store::StoreConfig { root, size_limit };
                    if let Err(error) = engine.open_content_store(&store_config) {
                        eprintln!("dartq-daemon: content store disabled: {error}");
                    }
                }
                if let Some(store) = &store {
                    let header = engine.snapshot_header();
                    if let Some(snapshot) = store.load::<PersistedFacts>(&header) {
                        engine.ingest_facts_snapshot(snapshot);
                    }
                }
                Ok(id)
            };
        let default_context = open(&mut runtime, config)?;
        // The trace sink arms the default (tagless) context's engine
        // only: one sink is one writer, and the shell creates it before
        // assembly (the analyze face's `TraceSink::create` posture).
        // Declared extra contexts run untraced.
        if let Some(sink) = session_runtime.trace {
            // Invariant: the default context opened above and lives for the session.
            runtime
                .context_state_mut(default_context)
                .expect("the default context opened above")
                .set_trace_sink(Some(sink));
        }
        let mut contexts = FxHashMap::default();
        let mut context_ids = vec![default_context];
        for (tag, engine) in extra {
            let id = open(&mut runtime, engine)?;
            if !context_ids.contains(&id) {
                context_ids.push(id);
            }
            contexts.insert(tag, id);
        }
        // The assembly's workspace advisory (#741: the stale-config row, or
        // its #759 missing-config sibling) moves in as-is: the publish
        // channel renders it once at session start (the push site in
        // [`Self::service`]); the `dartq/analyze` pull never carries it
        // (#2657 — the pull answers the CLI's own document). The verdict is
        // stable across source edits; the config-input watch sweep is the
        // only mid-session re-evaluation
        // ([`Self::refresh_workspace_advisory`]).
        // The plugin set spawns eagerly at assembly:
        // the handshake completes before the first turn. An empty discovery
        // costs one options-file lookup and spawns nothing.
        let plugins = PluginSet::launch(
            &workspace_root,
            &pub_config,
            &config_dir,
            &dartq_sdk::dart_of_sdk_root(&sdk_root),
        );
        // The config-input baseline (#2596): stamped at assembly — the
        // advisory's own evaluation moment — so only a later disk move of
        // pubspec / package config / analysis options re-evaluates it.
        let config_stamps = config_input_stamps(&workspace_root);
        // The universe's own stamp (#2675): the package config the
        // assembled resolution was read from, as it sits right now.
        let package_stamp = commands::PackageStamp::read(config_dir.join("package_config.json"));
        // #2619: the debug registry's live counter, shared with the
        // manager wherever it lives (here or on the debug worker).
        let debug_live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Ok(Self {
            runtime,
            contexts,
            default_context,
            context_ids,
            workspace_root,
            sdk_root,
            next_cookie: 0,
            published: FxHashMap::default(),
            workspace_advisory,
            advisory_pushed: false,
            advisory_republish: None,
            rejected: FxHashMap::default(),
            rejected_pushes: Vec::new(),
            agents: FxHashMap::default(),
            worn: None,
            cursor: 0,
            changed: FxHashMap::default(),
            answer_epoch: 0,
            answers: AnswerCache::default(),
            publishes_due: false,
            settled: FxHashSet::default(),
            settle_owed: FxHashSet::default(),
            discovered: false,
            config_stamps,
            config_advisory: None,
            package_stamp,
            context_memory_limit_mib,
            context_content_store_limit,
            context_traced,
            serve_early: session_runtime.serve_early,
            refresh_skip_reported: false,
            symbols: commands::SymbolTable::default(),
            lint_memo: dartq_commands::lints::LintMemo::default(),
            gc_watermark: 0,
            gc_bytes_since_sweep: 0,
            gc_byte_limit: GC_BYTES_SINCE_SWEEP,
            delta_path_cap: MAX_DELTA_PATHS,
            live_path_cap: SESSION_MAX_LIVE_PATHS,
            ceiling_reported: false,
            staged: Vec::new(),
            write: None,
            reads: Vec::new(),
            warm_cookies: FxHashMap::default(),
            warm_next: None,
            cancelled: Vec::new(),
            plugins,
            plugin_path_panics: 0,
            publish_retry: None,
            publish_retry_blocked: false,
            publish_force: Vec::new(),
            fix_hosts: None,
            pub_config,
            config_dir,
            fixes: Vec::new(),
            fix_running: None,
            fix_done: bounded(MAX_QUEUED_FIX_MAILS),
            fix_budget: FIX_TIME_BUDGET,
            debug: crate::debug::DebugManager::sharing(Arc::clone(&debug_live)),
            debug_live,
            debug_dispatch: None,
            test: crate::test::TestManager::default(),
            mapped_pool,
            quit: CancellationToken::new(),
            snapshot: SnapshotSink {
                store,
                dirty: false,
                last_apply: None,
            },
        })
    }

    /// Binds the session's quit cell (#2729): the caller's flag —
    /// the serve loop's signal-hook `Arc<AtomicBool>` — becomes the
    /// cell every analysis token polls, so a mid-turn signal write
    /// lands inside the engine checkpoints' stride instead of waiting
    /// out the turn, while the same write stays observable to the
    /// caller's own poll. Call before the first analysis: rebinding
    /// after a token clone escaped severs the link (the serve loop
    /// binds at assembly; nothing else clones the token).
    pub fn bind_quit_flag(&mut self, flag: Arc<std::sync::atomic::AtomicBool>) {
        self.quit = CancellationToken::from_flag(flag);
    }

    /// Cancels the session's analysis token — the shutdown-ladder arm
    /// for exits that never came through the bound flag (idle reap,
    /// unrecoverable listener): idempotent, and a no-op against an
    /// already-flipped cell. After it, every later analysis cancels at
    /// its first checkpoint — the session-level quit fact, which the
    /// ladder follows to death anyway.
    pub fn cancel_analysis(&self) {
        self.quit.cancel();
    }

    /// The session-start workspace sweep: discover the whole analyzed set
    /// into every context (content is shared, each engine interns its own
    /// residency) and enqueue the initial default-context analysis read
    /// (its publishes flow from the turn's drain). The walked set is the
    /// `analysis.setAnalysisRoots`-equivalent whole-root set — every
    /// package root inside the bound plus each discovered nested context
    /// root carved out of its enclosing root; see the module docs'
    /// "Analyzed set" section for the contract and its oracle.
    ///
    /// # Errors
    ///
    /// Discovery I/O.
    pub fn sweep(&mut self) -> Result<(), SessionError> {
        self.discovered = true;
        // Re-discovery re-enqueues the whole walk's content: every context
        // reopens the settle (#4268).
        self.settled.clear();
        for index in 0..self.context_ids.len() {
            self.engine_mut(self.context_ids[index])
                .discover_workspace()?;
        }
        // The initial analysis carries publish duty: a `dartq/cancel` can
        // legally void the sweep read's only request (the cancel lands
        // before the first drain), and the surviving zero-request read
        // must still run the base analysis, or a client that goes quiet
        // never receives any workspace publish.
        self.publishes_due = true;
        self.ensure_read(self.default_context, Tier::Normal);
        Ok(())
    }

    /// The watch face's boot tick (#2609): stages the base-view analysis
    /// read — the same request-less, publish-carrying read [`Self::sweep`]
    /// enqueues — while the workspace walk itself stays lazy: it rides this
    /// turn's drain (`refresh_workspace_state`), the exact seam a client's
    /// first analyze takes, so a `--watch` session still publishes its base
    /// view with no client frame (#2591 retired the eager startup sweep
    /// that used to carry it). A no-op once the workspace has been walked:
    /// whatever engine-work intake set that flag already drained its own
    /// publish duty, and re-analyzing a booted workspace would only repeat
    /// the cold cost.
    pub(crate) fn stage_base_view(&mut self) {
        if self.discovered {
            return;
        }
        self.publishes_due = true;
        self.ensure_read(self.default_context, Tier::Normal);
    }

    /// The drain-seam workspace refresh (#2591's lazy boot, #2596's
    /// freshness): the first engine-work turn discovers every context;
    /// every later one re-walks under the engine's (mtime, size) stamp
    /// guard, so an out-of-band edit lands in the next analyze at
    /// pure-stat cost on a quiet tree. Config inputs (the root pubspec,
    /// the package config, the analysis options) re-evaluate the
    /// workspace advisory when their stamps move — a mid-session
    /// `dart pub get` heals its verdict instead of the session answering
    /// with the assembly-time one forever. A failed walk is logged and
    /// the turn proceeds on whatever loaded (the pre-#2591 startup
    /// sweep's failure posture).
    fn refresh_workspace_state(&mut self) {
        if self.discovered {
            let cap = self.live_path_cap;
            // The answer cache's freshness leg (#4240): a pass that
            // reloaded or removed anything changed the engine content a
            // cached answer froze, and a pass that could not look leaves
            // the tree's state unknown — either way the next analyze
            // revalidates from scratch. A clean pass over every context
            // changes nothing (paths the live-path ceiling skipped were
            // never resident, so the analyzed view stands).
            let mut moved = false;
            for index in 0..self.context_ids.len() {
                match self
                    .engine_mut(self.context_ids[index])
                    .refresh_workspace(cap)
                {
                    Ok(stats) => {
                        moved |= stats.reloaded > 0 || stats.removed > 0;
                        if stats.skipped > 0 && !self.refresh_skip_reported {
                            self.refresh_skip_reported = true;
                            eprintln!(
                                "dartq-daemon: workspace refresh skipped {} new path(s) past the \
                                 {}-path session live-path ceiling; they load when the session \
                                 shrinks or a new session starts",
                                stats.skipped, cap,
                            );
                        }
                    }
                    Err(error) => {
                        moved = true;
                        eprintln!("dartq-daemon: workspace refresh failed: {error}");
                    }
                }
            }
            if moved {
                self.invalidate_answers();
                // Reloaded or removed content reopens the settle (#4268).
                self.settled.clear();
            }
        } else {
            self.discovered = true;
            for index in 0..self.context_ids.len() {
                if let Err(error) = self
                    .engine_mut(self.context_ids[index])
                    .discover_workspace()
                {
                    eprintln!("dartq-daemon: workspace discovery failed: {error}");
                }
            }
        }
        // The serve face's `dartq.yaml` advisory (#4106): ticked on this
        // same drain, beside the stamps check — stderr only (no intake,
        // no context refresh, no restart), and a no-op on the watch face,
        // whose thread's route owns the advisory there.
        self.advise_config_change();
        // The stamps were noted at assembly (the advisory's evaluation
        // moment), so a first-turn comparison never misreads the
        // assembly's own stamps as a move: only a real config-input
        // change — on the discovery turn or any later one — re-derives
        // what the assembly derived from those inputs.
        if self.config_stamps_moved() {
            self.note_config_stamps();
            self.refresh_config_inputs();
        }
    }

    /// The warm-turn answer cache's invalidation (#4240): every state
    /// change the analysis a cached answer froze would observe bumps the
    /// epoch and drops the entries — the miss cost is one full turn, the
    /// stale-hit cost is wrong bytes, so the drop is wholesale and the
    /// sites are the ones that move engine content or the answer's fixed
    /// inputs (applied writes, workspace refresh reloads/removals or a
    /// failed walk, a changed workspace advisory — a leg of the rendered
    /// answer — and a universe rebuild, whose fresh context re-keys every
    /// file id). Nothing else moves them: the warm lane pre-computes what
    /// a later turn would compute, it never changes an input.
    fn invalidate_answers(&mut self) {
        self.answer_epoch += 1;
        self.answers.clear();
    }

    /// Serves a base group's every request from the warm-turn answer cache
    /// (#4240) when the whole group hits under `epoch`: the serialized
    /// answers clone straight into the turn (an `Arc` bump per request —
    /// no value is materialized, nothing re-serializes) and the group's
    /// engine turn (the whole-library replay revalidation a quiet tree
    /// pays for nothing) never runs. `None` on any non-cacheable request
    /// or any miss — the caller takes today's full path for the whole
    /// group, which answers the hitting shapes with the very bytes the
    /// cache holds.
    fn cached_answers(
        &mut self,
        context: ContextId,
        epoch: u64,
        requests: &[(RequestId, Request)],
    ) -> Option<Vec<(RequestId, Result<AnswerPayload, SessionError>)>> {
        // A request-less group is not a cache event: it exists to run the
        // base analysis (a due publish diff), never to serve answers.
        if requests.is_empty() {
            return None;
        }
        let mut served = Vec::with_capacity(requests.len());
        for (id, request) in requests {
            let key = answer_key(context, request)?;
            let hit = self.answers.get(&key)?;
            if hit.epoch != epoch {
                return None;
            }
            served.push((id.clone(), Ok(AnswerPayload::Wire(hit.wire.clone()))));
        }
        Some(served)
    }

    /// Stores a full path's rendered analyze answers (#4240): one entry
    /// per answered cacheable request (`keys`, precomputed beside the
    /// requests the answering fan-out consumed), keyed and sized at
    /// insert. The answer serializes exactly once here — the stored bytes
    /// are what a later hit re-serves — and the serialized length is the
    /// byte budget's unit, paid once per state change (a miss turn); a hit
    /// never serializes. An answer that cannot serialize is not cacheable:
    /// it ships this turn, never stores.
    fn store_answers(
        &mut self,
        epoch: u64,
        keys: &[Option<AnswerKey>],
        answers: &[(RequestId, Result<AnswerPayload, SessionError>)],
    ) {
        for (key, (_, answer)) in keys.iter().zip(answers) {
            let (Some(key), Ok(payload)) = (key, answer) else {
                continue;
            };
            let wire = match payload {
                AnswerPayload::Wire(bytes) => bytes.clone(),
                AnswerPayload::Value(value) => match serde_json::to_vec(value) {
                    Ok(encoded) => encoded.into(),
                    Err(_) => continue,
                },
            };
            self.answers
                .insert(key.clone(), CachedAnswer { epoch, wire });
        }
    }

    /// Records the config inputs' disk stamps: the workspace root's
    /// pubspec, package config, and analysis options — the advisory
    /// face's decisive inputs.
    fn note_config_stamps(&mut self) {
        self.config_stamps = config_input_stamps(&self.workspace_root);
    }

    /// Whether any config input's stamp moved since the last note — the
    /// cheap per-drain gate for the advisory re-evaluation.
    fn config_stamps_moved(&self) -> bool {
        self.config_stamps != config_input_stamps(&self.workspace_root)
    }

    /// Arms the session-side `dartq.yaml` restart advisory (#4106): the
    /// run loop's call when no watch thread owns the advisory — the serve
    /// face (and a watch-less daemon) get the same one-line restart cue
    /// the watch face's route emits. The arm takes the baseline, so only
    /// a later move of the governing project or global slot advises.
    /// `home` is injectable the way the watch face's options are;
    /// production passes the user's home directory.
    pub(crate) fn arm_config_advisory(&mut self, home: Option<&Path>) {
        self.config_advisory = Some(crate::watch::ConfigWatch::arm(&self.workspace_root, home));
    }

    /// One drain-side tick of the armed `dartq.yaml` advisory: prints the
    /// restart line once per settled governing-config change (the
    /// fingerprint state dedups across drains) and returns the advised
    /// slots' paths — empty when nothing moved or the advisory is unarmed.
    /// The returned paths are the observable for the exactly-once
    /// contract's tests, the way the watch face's metrics are.
    fn advise_config_change(&mut self) -> Vec<PathBuf> {
        match &mut self.config_advisory {
            Some(watch) => watch.advise_changed(),
            None => Vec::new(),
        }
    }

    /// The config-input watch's one re-derivation (#2675): a moved
    /// pubspec / package config / analysis options re-runs the shell
    /// edge's own resolution once — `engine_config_with_advisory` over
    /// the workspace root, the same evaluation the assembly performed —
    /// and feeds BOTH faces it answers: the advisory verdict
    /// ([`Self::adopt_workspace_advisory`], the #741/#2596 heal) and the
    /// analysis universe itself ([`Self::rebuild_universe`], #2675 — the
    /// routed answer must reflect the config bytes on disk at call time,
    /// so a mid-session `pub get` invalidates the assembled package
    /// graph instead of answering from it forever). A failed
    /// re-derivation is an observation, never a refusal: the assembled
    /// universe and the stored verdict stand, and the routed answer's
    /// carried stamp lets the caller catch the gap.
    fn refresh_config_inputs(&mut self) {
        match engine_config_with_advisory(&self.workspace_root, Some(&self.sdk_root)) {
            Ok((config, _, advisory)) => {
                self.adopt_workspace_advisory(advisory);
                self.rebuild_universe(config);
            }
            Err(error) => {
                eprintln!("dartq-daemon: workspace advisory re-evaluation skipped: {error}");
            }
        }
    }

    /// The universe rebuild (#2675): re-derives the default context over
    /// `config` — the fresh on-disk resolution — through the runtime's
    /// own config-fork face. `open_context` dedups by configuration key,
    /// so the move is honest in both directions: a content-neutral
    /// rewrite (pub get emitting identical bytes) dedups to the SAME
    /// context and only re-notes the stamp, and a real move opens a
    /// fresh engine over the new package graph while the old one closes.
    ///
    /// The swap runs at the drain seam, after [`Runtime::drain`] popped
    /// this turn's tasks: the popped reads re-point at the fresh id
    /// (their analysis then runs on the new universe, ahead of this
    /// turn's answers), the still-staged write applies on top of the
    /// fresh engine's discovered disk state, and the publish baseline
    /// clears so the next base read republishes the whole view (`FileIds`
    /// are per-engine; a stale baseline could alias another file).
    /// Warm-start, memory budget, and content-store arming mirror the
    /// assembly's `open` posture; the trace sink cannot travel (one
    /// sink, one writer, consumed by the old engine) and the rebuild
    /// logs and continues untraced. The plugin set relaunches over the
    /// fresh pub faces — the same discovery the assembly ran. Declared
    /// extra contexts keep their assembled universes (their fork
    /// dimensions are the shell's `dartq.yaml` contract; the production
    /// serve shell declares none, and the routed face answers the
    /// default context). Residual, by design: `since`-filtered delta
    /// faces see universe-driven row moves only through the publish
    /// channel — the per-path changed table has no entry for files no
    /// write touched.
    ///
    /// A failure at any step keeps the assembled universe (logged) —
    /// never a failed turn.
    fn rebuild_universe(&mut self, mut config: EngineConfig) {
        let stamp = commands::PackageStamp::read(config.config_dir.join("package_config.json"));
        let pub_config = Arc::clone(&config.pub_config);
        let config_dir = config.config_dir.clone();
        if let Some(pool) = &self.mapped_pool {
            config.store = dartq_engine::pooled_mmap_store(pool);
        }
        let old = self.default_context;
        let opened = self.runtime.open_context(dartq_engine::ContextConfig {
            engine: config,
            flags: 0,
        });
        let fresh = match opened {
            Ok(fresh) => fresh,
            Err(error) => {
                eprintln!("dartq-daemon: universe rebuild skipped: {error}");
                return;
            }
        };
        if fresh != old {
            // Invariant: `open_context` returned this id for a live context.
            let engine = self
                .runtime
                .context_state_mut(fresh)
                .expect("the context opened above");
            engine.set_memory_limit(Some(self.context_memory_limit_mib));
            if let Some(limit) = self.context_content_store_limit
                && let Some(root) = dartq_engine::store::default_root()
            {
                let store_config = dartq_engine::store::StoreConfig {
                    root,
                    size_limit: limit,
                };
                if let Err(error) = engine.open_content_store(&store_config) {
                    eprintln!("dartq-daemon: content store disabled: {error}");
                }
            }
            if let Some(store) = &self.snapshot.store {
                let header = engine.snapshot_header();
                if let Some(snapshot) = store.load::<PersistedFacts>(&header) {
                    engine.ingest_facts_snapshot(snapshot);
                }
            }
            if self.context_traced {
                eprintln!("dartq-daemon: the trace sink does not carry across a universe rebuild");
            }
            // The fresh context discovers its workspace here — ahead of
            // this turn's write apply and read analysis, the same order
            // the lazy boot's discovery pass produces.
            if let Err(error) = self.engine_mut(fresh).discover_workspace() {
                eprintln!("dartq-daemon: workspace discovery failed: {error}");
            }
            self.default_context = fresh;
            self.context_ids.retain(|id| *id != old);
            self.context_ids.insert(0, fresh);
            for read in &mut self.reads {
                if read.context == old {
                    read.context = fresh;
                }
            }
            // So do the warm tasks: the drain that runs this rebuild has
            // already popped its queued warm tasks, and one still naming
            // the closed context would step an engine that is gone.
            for context in self.warm_cookies.values_mut() {
                if *context == old {
                    *context = fresh;
                }
            }
            // The settle debt travels with the context id it was owed on: a
            // fresh universe owes its full turn all the same (#4297).
            if self.settle_owed.remove(&old) {
                self.settle_owed.insert(fresh);
            }
            if self.runtime.close_context(old).is_err() {
                // Invariant: the id came from assembly and was never
                // closed; a miss is a program bug, not input state.
                eprintln!("dartq-daemon: universe rebuild could not close the old context");
            }
            self.published.clear();
            self.publishes_due = true;
            // A fresh universe re-keys every file id and moves the answer's
            // package stamp (#4240): no frozen answer survives it, and no
            // context stays settled (#4268).
            self.invalidate_answers();
            self.settled.clear();
            self.pub_config = pub_config;
            self.config_dir = config_dir;
            let fresh_plugins = PluginSet::launch(
                &self.workspace_root,
                &self.pub_config,
                &self.config_dir,
                &dartq_sdk::dart_of_sdk_root(&self.sdk_root),
            );
            std::mem::replace(&mut self.plugins, fresh_plugins).shutdown();
        }
        // Either arm re-notes the stamp: the universe equals whatever
        // these on-disk bytes produce — fresh on a rebuild, unchanged on
        // a content-neutral rewrite.
        self.package_stamp = stamp;
    }

    /// The config-input watch sweep's advisory heal: re-runs the assembly's
    /// advisory face over the workspace root with the default context's
    /// resolved SDK — the same evaluation the shell edge ran once at
    /// assembly — and replaces the stored verdict wholesale: cleared when
    /// the fresh resolution carries none, updated when it does. Only the
    /// watched config inputs route here, so the source-edit stability the
    /// pull face documents stands.
    ///
    /// The publish face keeps the once-per-session economics: before the
    /// session-start push has fired, the stored replacement is enough (the
    /// start push carries the fresh verdict); after it, a changed verdict
    /// republishes the config URI exactly once — the fresh row when an
    /// advisory stands, the empty set that retracts a cleared one (the
    /// `dartq/diagnostics` push replaces per URI, so the empty set is the
    /// clear). An
    /// unchanged verdict stages nothing. A failed re-evaluation (an unusable
    /// SDK or assembly) is an observation, never a refusal: the stored
    /// verdict stands for the session.
    pub(crate) fn refresh_workspace_advisory(&mut self) {
        let fresh = match engine_config_with_advisory(&self.workspace_root, Some(&self.sdk_root)) {
            Ok((_, _, advisory)) => advisory,
            Err(error) => {
                eprintln!("dartq-daemon: workspace advisory re-evaluation skipped: {error}");
                return;
            }
        };
        self.adopt_workspace_advisory(fresh);
    }

    /// Installs a freshly evaluated advisory verdict — [`Self::
    /// refresh_workspace_advisory`]'s body over an already-computed
    /// verdict, so the watch's one re-derivation feeds the rebuild and
    /// the heal without a second SDK load.
    fn adopt_workspace_advisory(&mut self, fresh: Option<WorkspaceAdvisory>) {
        if fresh == self.workspace_advisory {
            return;
        }
        let previous = std::mem::replace(&mut self.workspace_advisory, fresh);
        // A moved verdict is a leg of the rendered analyze answer (#4240):
        // the next one re-renders, never serves the frozen bytes.
        self.invalidate_answers();
        if !self.advisory_pushed {
            return;
        }
        let publish = match (&self.workspace_advisory, previous) {
            (Some(advisory), _) => Publish {
                uri: uri::from_path(advisory.config_path()),
                diagnostics: vec![advisory_row(advisory)],
            },
            (None, Some(previous)) => Publish {
                uri: uri::from_path(previous.config_path()),
                diagnostics: Vec::new(),
            },
            // Both verdicts clear: a stale watch event with nothing to
            // republish (the equality gate above makes this unreachable
            // today). Degrade as the function's established posture — log
            // and keep the stored state, never a panic on a watch-event
            // interleaving.
            (None, None) => {
                eprintln!("dartq-daemon: stale workspace advisory event; republish skipped");
                return;
            }
        };
        self.advisory_republish = Some(publish);
    }

    /// Records apply-path rejections (#1549): a rejection not already on
    /// the books at the same size updates the map and stages its advisory
    /// push plus one stderr line (the daemon's human face, aligned with the
    /// CLI analyze face's notice); a repeat stages nothing — the engine
    /// re-fires the event on every oversized sync of unchanged bytes, and
    /// the map is the throttle.
    fn note_rejections(&mut self, rejections: Vec<(PathBuf, u64)>) {
        for (path, len) in rejections {
            if self.rejected.get(&path) == Some(&len) {
                continue;
            }
            self.rejected.insert(path.clone(), len);
            eprintln!(
                "dartq-daemon: skipped {}: source exceeds the \
                 {MAX_SOURCE_BYTES}-byte analysis capacity",
                path.display()
            );
            self.rejected_pushes.push(Publish {
                uri: uri::from_path(&path),
                diagnostics: vec![rejection_row()],
            });
        }
    }

    /// Retracts a healed rejection: the file landed under the capacity (a
    /// write applied without a rejection event) or left the view (a
    /// removal), so the empty-set push clears the advisory row at the
    /// client — the advisory heal's retract arm, mirrored (#741).
    fn clear_rejection(&mut self, path: &Path) {
        if self.rejected.remove(path).is_some() {
            self.rejected_pushes.push(Publish {
                uri: uri::from_path(path),
                diagnostics: Vec::new(),
            });
        }
    }

    /// `dartq/sync` and watch-mode intake: syncs each reported
    /// path's on-disk bytes into the base view — the whole-file
    /// overlay-equivalent the change-detection discipline names — and
    /// co-queues the Normal-tier read the publish push rides on. The
    /// reported paths are the on-disk truth, so a path that is new or
    /// changed queues the same set the sweep's discovery takes (new files
    /// enter the analysis) and a vanished path queues a removal (the file
    /// drops out of the view).
    ///
    /// Per-path independence: an unreadable file is logged and skipped —
    /// change reports are hints, and the analysis's content check stays the
    /// truth.
    ///
    /// The batch is admitted atomically past the session live-path ceiling
    /// (`SESSION_MAX_LIVE_PATHS`, #1887) before anything is read or
    /// staged: a batch that would push the engine's interned-path count
    /// past it stages nothing and answers [`SessionError::InvalidParams`]
    /// (the wire faces map it to `INVALID_PARAMS`; the notification faces
    /// report it through the unanswerable-failure idiom), plus the one-time
    /// `ResidencyDegradeLog` row naming the ceiling.
    ///
    /// # Errors
    ///
    /// [`SessionError::InvalidParams`] when the batch would push the
    /// session's distinct interned-path count past
    /// `SESSION_MAX_LIVE_PATHS`.
    pub fn queue_disk_changes(&mut self, paths: &[PathBuf]) -> Result<(), SessionError> {
        if paths.is_empty() {
            return Ok(());
        }
        self.admit_live_paths(paths)?;
        let mut synced = false;
        for path in paths {
            match fs::read(path) {
                Ok(bytes) => {
                    self.stage(OverlayChange::Set {
                        path: path.clone(),
                        bytes,
                    });
                    synced = true;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.stage(OverlayChange::Remove { path: path.clone() });
                    synced = true;
                }
                Err(error) => {
                    eprintln!(
                        "dartq-daemon: watch sync skipped {}: {error}",
                        path.display()
                    );
                }
            }
        }
        if synced {
            self.ensure_write();
            self.ensure_read(self.default_context, Tier::Normal);
        }
        Ok(())
    }

    /// The session live-path ceiling's admission gate (#1887 D1): the batch
    /// is refused whole when its distinct not-yet-interned paths would push
    /// the engine's interned-path count past [`Self::live_path_cap`]. The
    /// count reads the default context's own `FileTable` intern count — the
    /// session-lifetime distinct-path figure itself (ids are immortal and
    /// slots never shrink), no parallel counter. Cost: one memoized
    /// normalization probe per batch path, nothing on the apply path.
    ///
    /// On trip: one `ResidencyDegradeLog` row naming the ceiling (once per
    /// session, anchored at the batch's first already-interned path — a
    /// whole-new batch anchors at its first path, interned for the row
    /// only: an id, never content or residency), one stderr line (the
    /// daemon's human face, the rejection-notice posture), and the
    /// structured `INVALID_PARAMS` error. Never a panic, never a silent
    /// drop.
    fn admit_live_paths(&mut self, paths: &[PathBuf]) -> Result<(), SessionError> {
        let engine = self.engine(self.default_context);
        let files = engine.file_table();
        let live = files.len();
        let mut fresh = FxHashSet::default();
        for path in paths {
            if files.try_file_id(path).is_none() {
                fresh.insert(path.as_path());
            }
        }
        if live.saturating_add(fresh.len()) <= self.live_path_cap {
            return Ok(());
        }
        let message = format!(
            "session live-path ceiling exceeded: refusing the batch of {} paths \
             ({} interned, {} new) past the {}-path session ceiling; \
             start a new session or shrink the workspace",
            paths.len(),
            live,
            fresh.len(),
            self.live_path_cap,
        );
        // The one-time degrade row's anchor resolves while the table
        // borrow is live (the batch's first already-interned path, else
        // the batch's first path — interned by the note face for the row
        // only); the flag write and the record follow once it ends.
        let anchor = if self.ceiling_reported {
            None
        } else {
            Some(
                paths
                    .iter()
                    .find(|path| files.try_file_id(path).is_some())
                    .unwrap_or(&paths[0]),
            )
        };
        if let Some(anchor) = anchor {
            self.ceiling_reported = true;
            self.engine_mut(self.default_context)
                .note_live_path_ceiling(anchor);
        }
        eprintln!("dartq-daemon: rejecting sync batch: {message}");
        Err(SessionError::InvalidParams(message))
    }

    /// A `dartq/*` request: resolves its `context` tag to the engine
    /// context that answers it, attaches to that context's queued read task
    /// (or queues one), stamped with the context's epoch at enqueue.
    /// Answered at the drain, in drain order — the coalesced analysis runs
    /// once, and each request's command shapes its own answer from the
    /// post-write state. Crate-internal: the wire face is
    /// [`crate::server`]'s method table.
    pub(crate) fn queue_command(&mut self, id: RequestId, request: Request) {
        // The session-wide serve-early opt-in (#4268): a `dartq daemon
        // --serve-early` session ORs its flag into every analyze ask at
        // intake — the request-level parameter still opts a single ask in
        // on an unflagged session, and there is no per-request opt-out.
        let mut request = request;
        if self.serve_early
            && let Request::Analyze { serve_early, .. } = &mut request
        {
            *serve_early = true;
        }
        let context = self.route(request.context());
        self.ensure_read(context, Tier::Interactive);
        if let Some(pending) = self
            .reads
            .iter_mut()
            .find(|pending| pending.context == context)
        {
            pending.requests.push((id, request));
        }
    }

    /// `dartq/fix` / `dartq/assists`: stages one plugin-dispatch job on the
    /// default context's epoch — the same read-task stamping the engine-view
    /// faces take, `Interactive` (a client waits on the answer) — so a
    /// cancel that advances the epoch voids it for free, and a batched write
    /// still applies before it runs. The job executes off the main loop at
    /// the drain (see the module's fix-dispatch notes); the parameters were
    /// decoded and their paths resolved at intake.
    pub(crate) fn queue_fix(&mut self, id: RequestId, job: FixJob) {
        let cookie = self.next_cookie();
        // Invariant: the default context is opened at assembly and never closed, so the
        // enqueue cannot reject it.
        self.runtime
            .enqueue(self.default_context, false, Tier::Interactive, cookie)
            .expect("the default context lives for the session");
        self.fixes.push(PendingFix { id, job, cookie });
    }

    /// `dartq/overlay.set`: stages (merging per path) one agent's content
    /// deltas — whole-file replacement bytes, or a `null` tombstone that
    /// excludes the path from the agent's view. Lazy — no analysis runs
    /// here; the next request naming the agent materializes the view.
    /// Bumps the delta cursor once.
    ///
    /// Every path is confined to the workspace root before anything lands
    /// (`confine_to_workspace` — the write-face trust boundary, #947 F4),
    /// and the agent's post-merge staged set is bounded
    /// (`MAX_OVERLAY_FILES` / `MAX_OVERLAY_BYTES`, #947 F3 — tombstones
    /// count as files but carry no bytes) and every agent's combined
    /// staging is bounded (`MAX_OVERLAY_TOTAL_BYTES`, #962 P3-2). A
    /// rejection
    /// is atomic: nothing stages, and a new agent's table entry is not
    /// created.
    ///
    /// # Errors
    ///
    /// [`SessionError::InvalidParams`] when the agent would exceed
    /// `MAX_AGENTS` (clear one first), a path escapes the workspace root,
    /// the merged staged set would exceed the per-agent file/byte caps, or
    /// the session-wide staged total would exceed
    /// `MAX_OVERLAY_TOTAL_BYTES`.
    pub fn set_overlay(
        &mut self,
        agent: &str,
        files: Vec<(PathBuf, StagedFile)>,
    ) -> Result<(), SessionError> {
        if !self.agents.contains_key(agent) && self.agents.len() >= MAX_AGENTS {
            return Err(SessionError::InvalidParams(format!(
                "too many live agent overlays ({MAX_AGENTS}); clear one first"
            )));
        }
        if files.is_empty() {
            return Ok(());
        }
        let staged: Vec<(PathBuf, StagedFile)> = files
            .into_iter()
            .map(|(path, file)| Ok((confine_to_workspace(&self.workspace_root, &path)?, file)))
            .collect::<Result<_, SessionError>>()?;
        // The per-agent bounds, computed over the merged view (an incoming
        // entry overwrites its staged predecessor — either direction,
        // content→tombstone or tombstone→content) before anything is
        // inserted.
        let existing = self.agents.get(agent);
        let (mut count, mut total) = existing.map_or((0usize, 0usize), |overlay| {
            (
                overlay.files.len(),
                overlay
                    .files
                    .values()
                    .fold(0usize, |sum, file| sum.saturating_add(file.len())),
            )
        });
        for (path, file) in &staged {
            if let Some(prev) = existing.and_then(|overlay| overlay.files.get(path)) {
                total = total.saturating_sub(prev.len()).saturating_add(file.len());
            } else {
                count += 1;
                total = total.saturating_add(file.len());
            }
        }
        if count > MAX_OVERLAY_FILES {
            return Err(SessionError::InvalidParams(format!(
                "agent overlay exceeds the {MAX_OVERLAY_FILES}-file cap ({count}); clear or commit first"
            )));
        }
        if total > MAX_OVERLAY_BYTES {
            return Err(SessionError::InvalidParams(format!(
                "agent overlay exceeds the {} MiB byte cap ({total}); clear or commit first",
                MAX_OVERLAY_BYTES >> 20
            )));
        }
        // The session-wide bound (#962 P3-2), recomputed over every live
        // agent with this request's merged delta applied: staging grows
        // only here, so one check gates all agents and self-heals from any
        // clear, commit, or eviction since the last call. The walk is
        // O(staged files) — lengths only — microseconds at the 256-agent
        // table's cap.
        let others: usize = self
            .agents
            .iter()
            .filter(|(id, _)| id.as_str() != agent)
            .flat_map(|(_, overlay)| overlay.files.values())
            .fold(0usize, |sum, file| sum.saturating_add(file.len()));
        if others.saturating_add(total) > MAX_OVERLAY_TOTAL_BYTES {
            return Err(SessionError::InvalidParams(format!(
                "session overlay exceeds the {} MiB total cap ({}); clear or commit first",
                MAX_OVERLAY_TOTAL_BYTES >> 20,
                others.saturating_add(total)
            )));
        }
        let entry = self.agents.entry(agent.to_owned()).or_default();
        self.cursor += 1;
        for (path, file) in staged {
            let staged_entry = match file {
                StagedFile::Bytes(bytes) => OverlayEntry::Content {
                    bytes,
                    set_at: self.cursor,
                },
                StagedFile::Removed => OverlayEntry::Removed {
                    set_at: self.cursor,
                },
            };
            entry.files.insert(path, staged_entry);
        }
        Ok(())
    }

    /// `dartq/overlay.clear`: evicts the agent's staged view (idempotent).
    pub fn clear_overlay(&mut self, agent: &str) {
        self.agents.remove(agent);
    }

    /// Whether `agent` has a live overlay view (the server's queue-time
    /// `agent_id` validation).
    pub(crate) fn has_agent(&self, agent: &str) -> bool {
        self.agents.contains_key(agent)
    }

    /// Whether `tag` names a declared context (the server's queue-time
    /// `context` validation).
    pub(crate) fn has_context(&self, tag: &str) -> bool {
        self.contexts.contains_key(tag)
    }

    /// Resolves a request's context tag to its engine context: `None` is
    /// the default. An unknown tag cannot reach here — the server validated
    /// it at intake ([`Session::has_context`]).
    fn route(&self, tag: Option<&str>) -> ContextId {
        match tag {
            // Invariant: the server validated the tag against `has_context` at intake.
            Some(tag) => self
                .contexts
                .get(tag)
                .copied()
                .expect("the tag was validated at intake"),
            None => self.default_context,
        }
    }

    /// `dartq/overlay.commit`: writes the agent's
    /// staged whole-file buffers back to the worktree, merges them into the
    /// base view — the same whole-file overlay change a watch sync takes —
    /// and frees the agent's staged entries (the base owns the committed
    /// content; the agent's view falls through to it). The merge applies at
    /// the queued write task's drain (affected `ContentId`s recompute, the
    /// publish diff drains); this face answers once the bytes are on disk.
    /// Returns the committed file count.
    ///
    /// The write-back is whole-buffer replacement, consistent with the
    /// overlay's own M1 semantics: the staged buffer IS the end state, so
    /// there is no offset arithmetic to go stale — an agent buffer that
    /// drifted from the disk text it started from simply writes over it.
    ///
    /// # Errors
    ///
    /// [`SessionError::InvalidParams`] for an unknown agent, or when a
    /// staged path fails the commit-time canonical confinement (#947 F4 —
    /// e.g. a symlink planted in the worktree now points outside the root;
    /// the write itself opens its leaf `O_NOFOLLOW`, so a symlink swapped
    /// in after the check fails the write instead of being followed);
    /// [`SessionError::Io`] when a disk write fails — files already written
    /// stay written (the write-back is not transactional; the base view
    /// catches up through the next sync), nothing merges, and the agent's
    /// view stays intact.
    ///
    /// # Panics
    ///
    /// Never in practice: the second table lookup repeats the first's
    /// proven agent id, so the `expect` is a structural invariant, not
    /// input-dependent.
    pub fn commit_overlay(&mut self, agent: &str) -> Result<usize, SessionError> {
        let Some(overlay) = self.agents.get(agent) else {
            return Err(SessionError::InvalidParams(format!(
                "unknown agent_id: {agent}"
            )));
        };
        if overlay.files.is_empty() {
            return Ok(0);
        }
        // The clone is bounded by the per-agent byte cap (#947 F3), so the
        // 2× staged-bytes transient peak is small by construction.
        // Content entries write back; tombstones delete — the agent's
        // declared end state excludes the path, and the commit is that
        // end state made real on disk.
        let mut committed: Vec<(PathBuf, Vec<u8>)> = Vec::with_capacity(overlay.files.len());
        let mut deleted: Vec<PathBuf> = Vec::new();
        for (path, file) in &overlay.files {
            match file.content() {
                Some(bytes) => committed.push((path.clone(), bytes.to_vec())),
                None => deleted.push(path.clone()),
            }
        }
        // The write boundary re-checks the confinement canonically (#947
        // F4): staging validated the paths lexically, but a symlink planted
        // in the worktree since could aim a write outside the root.
        let canonical_root = fs::canonicalize(&self.workspace_root)?;
        for (path, _) in &committed {
            ensure_canonical_child(&canonical_root, path)?;
        }
        for path in &deleted {
            ensure_canonical_child(&canonical_root, path)?;
        }
        // Write-back first: nothing merges until every file is on disk.
        for (path, bytes) in &committed {
            write_committed(path, bytes)?;
        }
        // A tombstone's target may already be gone from the worktree —
        // the commit's end state is absence either way, so a NotFound
        // delete is success (the same idempotence `overlay.clear` has).
        for path in &deleted {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(SessionError::Io(error));
                }
            }
        }
        let count = committed.len() + deleted.len();
        for (path, bytes) in committed {
            self.stage(OverlayChange::Set { path, bytes });
        }
        for path in deleted {
            self.stage(OverlayChange::Remove { path });
        }
        // Invariant: the lookup repeats the `agents.get(agent)` proven above; nothing
        // removes the entry in between.
        self.agents
            .get_mut(agent)
            .expect("the agent was checked above")
            .files
            .clear();
        self.ensure_write();
        self.ensure_read(self.default_context, Tier::Normal);
        Ok(count)
    }

    /// The workspace root the session's context was assembled from.
    pub(crate) fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Queues one `dartq/debug/*` request on the debug worker,
    /// spawning the worker (with the registry moved onto it) at the
    /// first debug request. `None` means the request is dispatched and
    /// its answer arrives on [`Session::complete_debug`]; `Some` is an
    /// intake-time structured answer for a request the worker cannot
    /// take (#2587: the queue is bounded, the worker gone is reported).
    pub(crate) fn debug_request(
        &mut self,
        id: RequestId,
        method: &str,
        params: serde_json::Value,
    ) -> Option<Response> {
        let root = self.workspace_root.clone();
        // The handover leaves a fresh, still-sharing manager in place so
        // a later worker respawn (the dead-dispatch retirement below)
        // re-hands over the same live counter.
        let fresh = crate::debug::DebugManager::sharing(Arc::clone(&self.debug_live));
        let dispatch = self
            .debug_dispatch
            .get_or_insert_with(|| DebugDispatch::spawn(std::mem::replace(&mut self.debug, fresh)));
        dispatch.send(DebugJob {
            id,
            method: method.to_owned(),
            params,
            root,
        })
    }

    /// Pops one completed debug answer if any is ready. A worker that
    /// died (its completion channel disconnected) is retired here: the
    /// dispatch is dropped so the main loop stops selecting on the dead
    /// channel, the live counter resets (the dead worker's sessions
    /// dropped with it — #2619's containment), and the next debug
    /// request spawns a fresh worker.
    pub(crate) fn complete_debug(&mut self) -> Option<Response> {
        let dispatch = self.debug_dispatch.as_ref()?;
        match dispatch.completions().try_recv() {
            Ok(response) => Some(response),
            Err(crossbeam_channel::TryRecvError::Empty) => None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                self.debug_dispatch = None;
                self.debug_live
                    .store(0, std::sync::atomic::Ordering::Relaxed);
                None
            }
        }
    }

    /// How many debug sessions are live right now — the serve loop's
    /// idle probe (#2619: an attached debug session means the daemon is
    /// not idle). Cheap: one relaxed atomic load, valid whichever side
    /// of the worker handover the registry lives on.
    #[must_use]
    pub fn debug_sessions_len(&self) -> usize {
        self.debug_live.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The live counter's shareable handle — the same count as
    /// [`Self::debug_sessions_len`], for threads that cannot borrow the
    /// session (#2632: the heartbeat thread advertises the held-session
    /// count in the state record, and the reaper's SIGTERM grace scales
    /// by it). Relaxed like every read of it; whichever side of the
    /// worker handover the registry lives on keeps it in step.
    #[must_use]
    pub fn debug_sessions_counter(&self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        std::sync::Arc::clone(&self.debug_live)
    }

    /// The graceful-shutdown leg (#2619): detach (resume) every live
    /// debug session through the worker, each bounded by dartq-debug's
    /// release budget, and mark each orphan manifest released. The wait
    /// window covers the full sequential ladder (one budget per held
    /// session, plus one); a straggler answer from a disconnected
    /// client sitting ahead of the shutdown answer in the completion
    /// channel is skipped. `None` means nothing was confirmed released
    /// (no worker, nothing held, queue full, or the window expired) —
    /// the caller proceeds with shutdown either way: the reaper's
    /// SIGKILL escalation, not this window, is the hard bound.
    pub fn debug_shutdown(&mut self) -> Option<usize> {
        let dispatch = self.debug_dispatch.as_ref()?;
        let held = self.debug_live.load(std::sync::atomic::Ordering::Relaxed);
        if held == 0 {
            return Some(0);
        }
        let job = DebugJob {
            id: RequestId::Str(crate::debug::SHUTDOWN_JOB_ID.into()),
            method: crate::debug::DEBUG_SHUTDOWN.to_owned(),
            params: serde_json::Value::Null,
            root: self.workspace_root.clone(),
        };
        if dispatch.send(job).is_some() {
            return None; // queue full or worker gone — nothing to wait for
        }
        let ladder = dartq_debug::RELEASE_RESUME_BUDGET
            .saturating_mul(u32::try_from(held).unwrap_or(u32::MAX).saturating_add(1));
        let deadline = Instant::now() + ladder;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match dispatch.completions().recv_timeout(remaining) {
                Ok(response)
                    if matches!(&response.id, Some(RequestId::Str(id))
                        if id == crate::debug::SHUTDOWN_JOB_ID) =>
                {
                    let released = response
                        .result
                        .as_ref()
                        .and_then(|result| result["released"].as_u64())
                        .unwrap_or_default();
                    return Some(usize::try_from(released).unwrap_or_default());
                }
                // A straggler answer from a disconnected client — not
                // ours; keep waiting inside the window.
                Ok(_) => {}
                Err(_) => return None, // window spent or worker gone
            }
        }
    }

    /// The debug completions channel for the main loop's select —
    /// present once the worker exists.
    pub(crate) fn debug_completions(&self) -> Option<&crossbeam_channel::Receiver<Response>> {
        self.debug_dispatch
            .as_ref()
            .map(super::debug::DebugDispatch::completions)
    }

    /// How many `dartq/test/run` children are still running: while any
    /// lives the daemon is busy (never released, never idle).
    #[must_use]
    pub fn test_runs_live(&self) -> usize {
        self.test.live()
    }

    /// The `dartq/test/*` faces' run registry (the server answers those
    /// requests at intake against it).
    pub(crate) fn test_registry(&mut self) -> &mut crate::test::TestManager {
        &mut self.test
    }

    /// `dartq/cancel`: cancels one queued request by id, precisely
    /// (rust-analyzer cancels per id, not per batch). The coalesced read
    /// task is partitioned: the cancelled id answers `RequestCancelled` at
    /// the drain, while co-riding requests re-attach to a read task
    /// re-stamped at the fresh epoch. When the cancelled request rode the
    /// default context, every task the bump voided re-stamps through
    /// `Session::restamp_default_tasks` — the surviving read, the staged
    /// write, and the staged fix jobs (a write survives too: a zero-request
    /// read joins it, so the publish diff the cancelled read was carrying
    /// still runs — and with no write queued, a due publish diff, the
    /// sweep's first analysis, keeps the read alive on its own). Cancels on
    /// other contexts' reads re-stamp that context's
    /// surviving read alone — its write and fix jobs ride the default
    /// context's epoch, which the bump never touched.
    ///
    /// Cancelling an unknown or already-answered id is ignored — a
    /// duplicate cancel of a running dispatch whose answer is still queued
    /// counts as already-answered. The staged overlay edits are *not*
    /// cancellable (notifications carry no ids).
    ///
    /// # Panics
    ///
    /// Never in practice: the re-stamps enqueue against open session
    /// contexts, which live for the session.
    pub fn cancel_request(&mut self, id: &RequestId) {
        // A staged fix cancels like a read: the id answers `Cancelled`, the
        // job never dispatches, and the epoch bump voids the default
        // context's queued tasks — the survivors re-stamp below.
        if let Some(position) = self.fixes.iter().position(|pending| pending.id == *id) {
            self.fixes.remove(position);
            self.cancelled.push(id.clone());
            let _ = self.runtime.cancel(self.default_context);
            self.restamp_default_tasks();
            return;
        }
        // A running dispatch cannot be stopped (the worker owns the host
        // set): the late completion drops and the id answers `Cancelled` at
        // the next drain. One already answered past the budget is left
        // alone, and so is a duplicate cancel of the still-queued answer —
        // one entry in `cancelled` per id, or `service()` would answer it
        // twice.
        if let Some(run) = &mut self.fix_running
            && run.id == *id
        {
            if !run.expired && !run.cancelled {
                run.cancelled = true;
                self.cancelled.push(id.clone());
            }
            return;
        }
        let Some(read) = self
            .reads
            .iter()
            .position(|pending| pending.requests.iter().any(|(queued, _)| queued == id))
        else {
            return;
        };
        let mut pending = self.reads.remove(read);
        // Invariant: the scan above located this id in `requests`, so the position reads.
        let position = pending
            .requests
            .iter()
            .position(|(queued, _)| queued == id)
            .expect("the scan above proved the id is queued");
        let (cancelled, _) = pending.requests.remove(position);
        self.cancelled.push(cancelled);
        let _ = self.runtime.cancel(pending.context);
        // The survivor read re-joins the queue before the re-stamp (its
        // stale cookie is replaced there, its surviving requests kept); on
        // the default context a zero-request read still joins, carrying the
        // publish diff the cancelled read owned.
        let context = pending.context;
        let has_survivors = !pending.requests.is_empty();
        // A default-context read survives while work it could carry remains:
        // a staged write (the zero-request read joins it, so the write's
        // publish diff still drains) or a due publish diff (the sweep's
        // initial analysis — dropping the read there would leave a client
        // that cancels its first request and goes quiet with no publish at
        // all). Other contexts have no publish duty; their read survives
        // only with survivors.
        if has_survivors
            || (context == self.default_context && (self.write.is_some() || self.publishes_due))
        {
            self.reads.push(pending);
        }
        if context == self.default_context {
            // The bump voided every default-context stamp — the staged fix
            // jobs' and the write's included. Left stamped at the dead
            // epoch, a staged fix would drop silently at the drain: never
            // dispatch, never start its budget, never answer, and hold its
            // `fixes` entry forever. The shared restamp re-enqueues them
            // all at the fresh epoch.
            self.restamp_default_tasks();
        } else if has_survivors {
            // Other contexts' tasks keep their (still current) stamps; only
            // the surviving read re-stamps, keeping its tier.
            let index = self.reads.len() - 1;
            let tier = self.reads[index].tier;
            let cookie = self.next_cookie();
            // Invariant: `context` is a session-lived context, so the enqueue cannot reject it.
            self.runtime
                .enqueue(context, false, tier, cookie)
                .expect("the read's context lives for the session; read re-stamp cannot fail");
            self.reads[index].cookie = cookie;
        }
    }

    /// Re-enqueues every default-context task still staged after a cancel
    /// bumped the epoch — the surviving fix jobs, the coalesced read (its
    /// requests and tier kept), and the pending write. The fresh stamps are
    /// what lets them drain; the bump voided everything enqueued under the
    /// old one. Other contexts' tasks keep their (still current) stamps.
    ///
    /// The single restamp authority for a default-context cancel: both
    /// cancel arms (staged fix, coalesced read) route through here, so no
    /// task class can be left holding a dead epoch's stamp.
    fn restamp_default_tasks(&mut self) {
        for mut pending in std::mem::take(&mut self.fixes) {
            pending.cookie = self.next_cookie();
            // Invariant: the default context lives for the session, so the enqueue cannot reject it.
            self.runtime
                .enqueue(
                    self.default_context,
                    false,
                    Tier::Interactive,
                    pending.cookie,
                )
                .expect("the default context lives for the session; fix re-stamp cannot fail");
            self.fixes.push(pending);
        }
        for index in 0..self.reads.len() {
            if self.reads[index].context != self.default_context {
                continue;
            }
            let cookie = self.next_cookie();
            // Invariant: the default context lives for the session, so the enqueue cannot reject it.
            self.runtime
                .enqueue(self.default_context, false, self.reads[index].tier, cookie)
                .expect("the default context lives for the session; read re-stamp cannot fail");
            self.reads[index].cookie = cookie;
        }
        if self.write.is_some() {
            let cookie = self.next_cookie();
            // Invariant: the default context lives for the session, so the enqueue cannot reject it.
            self.runtime
                .enqueue(self.default_context, true, Tier::Normal, cookie)
                .expect("the default context lives for the session; write re-stamp cannot fail");
            self.write = Some(cookie);
        }
    }

    /// The turn's drain point: pops the scheduler in writer-priority order,
    /// applies every staged write (fanning out to every context), runs each
    /// context's coalesced read (partitioned into per-view groups), and
    /// drops stale tasks — dropped requests answer
    /// [`SessionError::Cancelled`]. Each task executes inside a
    /// panic boundary (daemon-audit finding 5): a panicking engine turn
    /// answers its requests `INTERNAL_ERROR` instead of killing the
    /// process, and the turn ends with the base view restored and the
    /// overlay store swept once its garbage crossed the threshold.
    ///
    /// # Panics
    ///
    /// Never escapes: engine panics are caught at the task boundary.
    /// Enqueue paths still `expect` the session contexts to live for the
    /// session, which is a structural invariant, not input-dependent.
    /// See the structural contract in the panics section above; the
    /// returned [`Turn`] carries the drain's publishes and answers.
    #[must_use]
    pub fn service(&mut self) -> Turn {
        // Intake invariant: staged residue implies a write task. The apply
        // containment re-stages WITHOUT re-enqueueing (a deterministic panic
        // must not become a self-driven loop), deferring the re-queue to the
        // next intake; this restores the invariant at the drain boundary so
        // every turn producer — a command, a fix job, the deferred publish
        // retry — applies the residue before its reads run (writer priority
        // orders the healed write first regardless of enqueue order). On
        // every other state the check is a no-op: content-bearing intakes
        // arm the write themselves.
        if !self.staged.is_empty() {
            self.ensure_write();
        }
        let report = self.runtime.drain();
        // The warm-cookie liveness snapshot: every cookie queued before
        // this drain either reaches its arm below (removed there) or was
        // stale-dropped by an epoch bump (still in the map — swept after
        // the loop). Cookies enqueued during the drain are not in the
        // snapshot and always retain.
        let warm_queued: FxHashSet<u64> = self.warm_cookies.keys().copied().collect();
        // The lazy-boot discovery (#2591): the first drain that actually
        // stages engine work walks the workspace here — ahead of this
        // turn's write arm, so staged client overlays apply on top of the
        // discovered disk state (last-wins), the same order the retired
        // eager startup sweep produced. Drains without engine work (a
        // status, debug, or test intake) never pay the walk.
        if !report.tasks.is_empty() {
            self.refresh_workspace_state();
        }
        let mut turn = Turn::default();
        // Paths this turn's write removed (empty on every write-free turn):
        // their publish-baseline entries drop once this turn's diff has run.
        let mut removed: Vec<PathBuf> = Vec::new();
        // The session-start advisory (#741): leads the first drain's
        // publishes — the CLI faces render the advisory ahead of the rows —
        // exactly once per session (`advisory_pushed`; every turn-producing
        // path runs through here, so the push rides whichever intake wakes
        // the loop first). The pull face keeps leading with the row across
        // source edits — the verdict is stable there; only the config-input
        // watch sweep can change it.
        if !self.advisory_pushed {
            self.advisory_pushed = true;
            if let Some(advisory) = &self.workspace_advisory {
                turn.publishes.push(Publish {
                    uri: uri::from_path(advisory.config_path()),
                    diagnostics: vec![advisory_row(advisory)],
                });
            }
        }
        // A healed verdict's one replacement push (staged by
        // [`Self::refresh_workspace_advisory`]): the fresh row, or the empty
        // set that retracts a cleared advisory at its previous anchor.
        // Cannot coincide with the session-start push — a heal stages a push
        // only after that has fired.
        if let Some(publish) = self.advisory_republish.take() {
            turn.publishes.push(publish);
        }
        // Cancelled requests were enqueued before every surviving task, so
        // their answers come first.
        turn.answers.extend(
            self.cancelled
                .drain(..)
                .map(|id| (id, Err(SessionError::Cancelled))),
        );
        for task in report.tasks {
            if task.write {
                let changes = std::mem::take(&mut self.staged);
                self.write = None;
                let context_ids = self.context_ids.clone();
                // The span-capacity rejections of this batch (#1549): the
                // overlay gate fires per context (the fan-out rejects the
                // same file everywhere), so one shared collector feeds the
                // dedupe map and the batch's own rejected set answers the
                // heal scan below.
                let mut rejections: Vec<(PathBuf, u64)> = Vec::new();
                let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    #[cfg(test)]
                    assert!(!crate::probe::take_write_panic(), "test-armed write panic");
                    // The base write fans out to every context: content is
                    // not a fork dimension, so each context's view
                    // of the workspace moves with the edit.
                    for context in context_ids {
                        // Invariant: `context_ids` holds the session's live contexts, so the apply
                        // cannot miss.
                        self.runtime
                            .apply_overlay(
                                context,
                                &changes,
                                &mut rejection_collector(&mut rejections),
                            )
                            .expect("a drain-live write references an open session context");
                    }
                }));
                if let Ok(()) = applied {
                    self.snapshot.note_apply();
                    self.cursor += 1;
                    // Content moved (#4240): no frozen answer survives a
                    // landed write, and the write's dirty libraries reopen
                    // the settle (#4268).
                    self.invalidate_answers();
                    self.settled.clear();
                    for change in &changes {
                        match change {
                            OverlayChange::Set { path, bytes } => {
                                // The store's inflow tally (#947 F7):
                                // identical content dedupes on put, so
                                // this is an upper bound on real growth.
                                self.gc_bytes_since_sweep += bytes.len() as u64;
                                self.changed.insert(path.clone(), self.cursor);
                                // The touched path owes the client one
                                // publish of its fresh state, whatever the
                                // rows turn out to be.
                                self.publish_force.push(path.clone());
                                // A landed Set heals a previously-rejected
                                // path (#1549): no rejection event for it
                                // in this batch means the bytes are under
                                // the capacity and resident again.
                                if !rejections.iter().any(|(rejected, _)| rejected == path) {
                                    self.clear_rejection(path);
                                }
                            }
                            OverlayChange::Remove { path } => {
                                // The file left the view: its delta cursor
                                // goes with it (a later re-creation
                                // re-inserts through the Set arm), and the
                                // path joins the turn's removals for the
                                // publish-baseline drop below.
                                self.changed.remove(path);
                                removed.push(path.clone());
                                // A removed path cannot stay rejected (#1549).
                                self.clear_rejection(path);
                            }
                        }
                    }
                    self.note_rejections(rejections);
                    self.evict_delta_paths();
                    self.publishes_due = true;
                    // Content changed: the publish-retry ladder's stop
                    // lifts — the #1310 fallback engages afresh for the
                    // new state.
                    self.publish_retry_blocked = false;
                } else {
                    eprintln!(
                        "dartq-daemon: overlay apply panicked; the write did not land; \
                         the edits are restaged for the next write task"
                    );
                    // The containment says the write did not land, but a
                    // mid-fan-out panic may have applied some contexts
                    // (#4240): treat the content as moved — one full turn
                    // is the cheap side of that uncertainty — and reopen the
                    // settle for the same reason (#4268).
                    self.invalidate_answers();
                    self.settled.clear();
                    // Re-stage the taken changes (last-wins merge with
                    // anything a new edit stages) WITHOUT re-enqueueing
                    // the write task: the next real intake re-queues via
                    // ensure_write and applies the merged latest bytes.
                    // Re-enqueueing here would retry the same panicked
                    // apply every drain — a deterministic panic must not
                    // become a self-driven loop. This is the deliberate
                    // asymmetry with the read path's bounded #1310
                    // self-driven retry (`schedule_publish_retry`): a
                    // retried analysis only re-runs a diff, while a
                    // self-retried write would re-apply the exact bytes
                    // that panicked, so the write path has no autonomous
                    // retry — the next real intake is the retry.
                    for change in changes {
                        self.stage(change);
                    }
                }
            } else if let Some(position) = self
                .fixes
                .iter()
                .position(|pending| pending.cookie == task.cookie)
            {
                // The fix job's epoch verified — its batch's writes applied
                // before it. The job runs off the main loop (see the
                // module's fix-dispatch notes): the dispatch moves to the
                // worker when the single slot is free, and re-stages
                // otherwise — it pops again at the next drain (the
                // completion's or the next batch's) and dispatches then.
                if self.fix_running.is_none() {
                    let pending = self.fixes.remove(position);
                    self.dispatch_fix(pending, &mut turn);
                } else {
                    let cookie = self.next_cookie();
                    // Invariant: the default context lives for the session, so the enqueue cannot
                    // reject it.
                    self.runtime
                        .enqueue(self.default_context, false, Tier::Interactive, cookie)
                        .expect("the default context lives for the session");
                    self.fixes[position].cookie = cookie;
                }
            } else if let Some(context) = self.warm_cookies.remove(&task.cookie) {
                // The `Tier::Background` arm (#2739): one bounded
                // `warm_step` per drained warm task, behind every write
                // and read the drain ordered ahead of it. The step runs
                // inside the same panic boundary discipline as every
                // engine turn — a warm that panicked must not kill the
                // loop (the engine's own boundaries cover the analysis;
                // the warm path is the same `&mut` surface).
                let quit = self.quit.clone();
                let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.engine_mut(context).warm_step(&quit)
                }));
                match step {
                    Ok(dartq_engine::WarmStep::More) => {
                        // Work remains armed: re-queue at the background
                        // tier — the next drain (tick- or intake-woken)
                        // continues the pass behind whatever foreground
                        // landed meanwhile.
                        let cookie = self.next_cookie();
                        self.runtime
                            .enqueue(context, false, Tier::Background, cookie)
                            .expect("session contexts live for the session");
                        self.warm_cookies.insert(cookie, context);
                    }
                    Ok(_) => {}
                    Err(_) => {
                        eprintln!(
                            "dartq-daemon: warm step panicked; the context's warm lane \
                             re-arms at the next settle"
                        );
                    }
                }
            } else {
                // Invariant: the popped task is a live read — the write, fix, and warm arms
                // did not claim its cookie.
                let position = self
                    .reads
                    .iter()
                    .position(|pending| pending.cookie == task.cookie)
                    .expect("a drain-live read task is still pending");
                let pending = self.reads.remove(position);
                self.read_turn(pending, &mut turn);
                // #4199: an analysis turn may have populated cold residency
                // (a fresh session's first analyze holds the whole
                // workspace's facts in memory) — the sink's dirty bit was
                // write-only before, so a session that only ever analyzed
                // never flushed its generation and the next session
                // cold-started from zero. Conservative by design: a turn
                // that changed nothing pays the debounced save's
                // written-keys dedupe, never a re-projection.
                self.snapshot.note_apply();
            }
        }
        // The turn's removals leave the publish baseline too: writes apply
        // before reads, so this turn's diff already observed each removal —
        // emitting the clearing push for a diagnosed file — and a file that
        // no longer exists must not keep a baseline entry (watch churn would
        // otherwise accumulate one per deleted file for the session's life).
        // A turn without removals drops nothing.
        for path in removed {
            if let Some(file) = self
                .engine(self.default_context)
                .file_table()
                .try_file_id(&path)
            {
                self.published.remove(&file);
            }
        }
        // The warm-lane sweep (#2739): cookies queued before this drain
        // that never reached the arm were stale-dropped (an epoch bump
        // voids a queued warm task like any other) — drop them so a
        // lingering cookie cannot block `ensure_warm`'s dedupe.
        self.warm_cookies
            .retain(|cookie, _| !warm_queued.contains(cookie));
        // The settle's enqueue: every context whose engine has warm work
        // armed carries one queued warm task (deduped per context). A
        // task queued here drains at the next turn's drain — behind any
        // foreground that lands first, and dropped stale if a write
        // bumps the epoch meanwhile.
        for index in 0..self.context_ids.len() {
            let context = self.context_ids[index];
            if self.engine(context).warm_pending() {
                self.ensure_warm(context);
            }
        }
        // The idle self-wake: while warm work is armed or queued the
        // loop wakes at WARM_TICK to keep stepping — the publish-retry
        // deadline's posture, timer-free. Foreground intake always wins:
        // the tick's drain runs the queued warm tasks behind whatever
        // else arrived.
        self.warm_next = if !self.warm_cookies.is_empty()
            || self
                .context_ids
                .iter()
                .any(|&context| self.engine(context).warm_pending())
        {
            Some(Instant::now() + WARM_TICK)
        } else {
            None
        };
        // Between turns the engine is base-resident: agent wears never
        // outlive the drain, so intake-time state reads and the next
        // drain's wear-time captures never see a stale view.
        self.restore_base_view();
        self.gc_if_due();
        // The drain's rejection advisories (#1549), delivered this turn:
        // the push is the client's only window on a file the analysis
        // excludes.
        turn.publishes.append(&mut self.rejected_pushes);
        turn
    }

    /// End-of-session flush: a dirty sink saves regardless of the debounce
    /// window (#306: the clean-shutdown write).
    pub fn flush_snapshot(&mut self) {
        if self.snapshot.dirty {
            self.snapshot.flush();
            self.save_generation();
        }
    }

    /// The session-end plugin teardown (#471 phase B): the graceful
    /// handshake per live runtime, both the cycle-fed set and the fix-face
    /// hosts (`Drop` alone is kill-only). Idempotent — both sets are taken.
    /// Errors log inside; teardown quality never fails the session.
    pub fn shutdown_plugins(&mut self) {
        std::mem::take(&mut self.plugins).shutdown();
        // A completion that landed before teardown reclaims the host set
        // for the graceful handshake; one still in flight returns to a dead
        // receiver and tears down kill-only when the worker finishes (every
        // round trip is manifest-budgeted, so the worker is bounded).
        if let Ok(mail) = self.fix_done.1.try_recv() {
            self.fix_hosts = Some(mail.hosts);
        }
        if let Some(hosts) = self.fix_hosts.take() {
            hosts.shutdown();
        }
    }

    /// Moves one staged fix job onto the worker thread (the single
    /// dispatch slot was free). The host set travels into the worker —
    /// launched there on first use, so the main loop never pays the
    /// handshakes — and returns through the completion mail. The progress
    /// notice rides the turn's notification pipeline. A spawn refusal (only
    /// under resource exhaustion) answers the request here: the failed
    /// closure drops, tearing its host set down kill-only, and nothing ran.
    fn dispatch_fix(&mut self, pending: PendingFix, turn: &mut Turn) {
        let root = self.workspace_root.clone();
        let sdk = self.sdk_root.clone();
        let done = self.fix_done.0.clone();
        let id = pending.id.clone();
        let method = pending.job.method();
        let job = pending.job;
        let hosts = self.fix_hosts.take();
        let pub_config = Arc::clone(&self.pub_config);
        let config_dir = self.config_dir.clone();
        let spawned = thread::Builder::new()
            .name("dartq-fix".into())
            .spawn(move || {
                fix_worker_body(
                    job,
                    hosts.unwrap_or_else(|| {
                        PluginHosts::launch(
                            &root,
                            &pub_config,
                            &config_dir,
                            &dartq_sdk::dart_of_sdk_root(&sdk),
                        )
                    }),
                    &done,
                    sdk,
                );
            });
        match spawned {
            Ok(_) => {
                turn.notifications.push(Notification::new(
                    "dartq/fixProgress",
                    json!({ "id": id_value(&id), "method": method }),
                ));
                self.fix_running = Some(FixRun {
                    id,
                    deadline: Instant::now() + self.fix_budget,
                    expired: false,
                    cancelled: false,
                });
            }
            Err(error) => {
                eprintln!("dartq-daemon: fix worker spawn failed: {error}");
                turn.answers.push((
                    id,
                    Err(SessionError::Internal(
                        "fix dispatch failed to start".into(),
                    )),
                ));
            }
        }
    }

    /// The fix dispatch's completion drain: fires the budget expiry,
    /// collects the worker's mail (`mail` is the select-received one;
    /// `try_recv` picks up any behind it), and — when a completion or the
    /// expiry moved state — drains the session, so the answers flow, staged
    /// work publishes, and the next staged fix dispatches. The quiet main
    /// loop calls this with `None` every iteration; with nothing to do the
    /// call is a no-op.
    pub(crate) fn complete_fix(&mut self, mail: Option<FixMail>) -> Turn {
        let mut turn = Turn::default();
        let mut moved = false;
        // The budget ceiling answers even though the worker still owns the
        // hosts; the slot frees when the late mail lands (it is discarded —
        // no second answer for one id).
        if let Some(run) = &mut self.fix_running
            && !run.expired
            && Instant::now() >= run.deadline
        {
            run.expired = true;
            moved = true;
            turn.answers.push((
                run.id.clone(),
                Err(SessionError::Internal(format!(
                    "the fix dispatch exceeded its budget ({:?})",
                    self.fix_budget
                ))),
            ));
        }
        if let Some(mail) = mail {
            self.absorb_fix(mail, &mut turn, &mut moved);
        }
        while let Ok(mail) = self.fix_done.1.try_recv() {
            self.absorb_fix(mail, &mut turn, &mut moved);
        }
        if moved {
            // The completion wakes the loop like a batch arrival: the drain
            // flushes whatever staged (publishes, cancelled answers) and
            // dispatches the next fix.
            let drained = self.service();
            turn.publishes.extend(drained.publishes);
            turn.notifications.extend(drained.notifications);
            turn.answers.extend(drained.answers);
        }
        turn
    }

    /// One completion mail: the host set comes home (the slot frees), and
    /// the answer goes out unless the budget already answered it or the
    /// client cancelled the request.
    fn absorb_fix(&mut self, mail: FixMail, turn: &mut Turn, moved: &mut bool) {
        *moved = true;
        self.fix_hosts = Some(mail.hosts);
        if let Some(run) = self.fix_running.take()
            && !run.expired
            && !run.cancelled
        {
            turn.answers
                .push((run.id, mail.outcome.map(AnswerPayload::Value)));
        }
    }

    /// The running dispatch's budget ceiling. `None` once the expiry
    /// answered — nothing is left to time out, and the late mail wakes the
    /// loop through the mailbox.
    pub(crate) fn fix_deadline(&self) -> Option<Instant> {
        self.fix_running
            .as_ref()
            .filter(|run| !run.expired)
            .map(|run| run.deadline)
    }

    /// The fix workers' completion mailbox: the main loop selects on it
    /// next to intake, so a completion wakes a quiet loop.
    pub(crate) fn fix_mailbox(&self) -> &Receiver<FixMail> {
        &self.fix_done.1
    }

    /// The dispatch budget seam (the slow-plugin tests shrink it).
    #[cfg(test)]
    fn set_fix_budget(&mut self, budget: Duration) {
        self.fix_budget = budget;
    }

    /// The GC byte-watermark seam (the F7 test shrinks it).
    #[cfg(test)]
    fn set_gc_byte_limit(&mut self, limit: u64) {
        self.gc_byte_limit = limit;
    }

    /// Content bytes stored since the last sweep (the F7 test's probe:
    /// zero means a sweep ran since the last crossing).
    #[cfg(test)]
    fn gc_bytes_since_sweep(&self) -> u64 {
        self.gc_bytes_since_sweep
    }

    /// The delta-path table cap's seam (the F8 tests shrink it).
    #[cfg(test)]
    fn set_delta_path_cap(&mut self, delta_paths: usize) {
        self.delta_path_cap = delta_paths;
    }

    /// The live-path ceiling's seam (the ceiling tests shrink it).
    #[cfg(test)]
    fn set_live_path_cap(&mut self, live_paths: usize) {
        self.live_path_cap = live_paths;
    }

    /// Replaces the session's plugin set (test seam): lets a gate inject a
    /// crafted set — e.g. an already-dead plugin — without going through
    /// the launch path's real child processes. Call before the first drain.
    #[cfg(test)]
    fn inject_plugins(&mut self, set: PluginSet) {
        self.plugins = set;
    }

    /// The generation save (#309, #306): one
    /// [`dartq_snapshot::GenerationHeader`] plus per-file fact entries per
    /// context, through the engine's own flush face
    /// ([`Engine::save_facts_snapshot`]). The header's context salt
    /// separates forked contexts' generation directories (#482 — target,
    /// declared variables, and analysis options ride the salt), so N
    /// contexts coexist collision-free in one store. A context whose
    /// configuration equals another's shares its generation (one save,
    /// one directory). Failures log and continue: the accelerator
    /// invariant makes an unwritten generation a future miss, never an
    /// error.
    fn save_generation(&self) {
        let Some(store) = self.snapshot.store.as_ref() else {
            return;
        };
        for &context in &self.context_ids {
            // Invariant: session contexts are opened at assembly and never closed, so the
            // state lookup cannot miss.
            let engine = self
                .runtime
                .context_state(context)
                .expect("session contexts live for the session");
            if let Err(error) = engine.save_facts_snapshot(store) {
                eprintln!("dartq-daemon: snapshot save skipped for context {context}: {error}");
            }
        }
    }

    /// The shared overlay store's live content count (the GC test's probe).
    #[cfg(test)]
    pub(crate) fn overlay_store_contents(&self) -> usize {
        self.runtime.stored_contents()
    }

    /// Distinct contents the shared mapped pool holds — the deduplicated
    /// entry count across every context (`SessionRuntime::pooled_mapped_store`'s
    /// residency face, the #483 once-per-content semantic's observability).
    /// `None` when the posture is off — the probe's honest "not armed"
    /// answer, not a zero.
    #[must_use]
    pub fn shared_store_contents(&self) -> Option<usize> {
        self.mapped_pool
            .as_ref()
            .map(dartq_engine::MappedContentPool::len)
    }

    /// Bytes the shared mapped pool holds in file-mapping slots — the
    /// evictable page-cache share of the pooled content heap, deduplicated
    /// across every context (`SessionRuntime::pooled_mapped_store`'s
    /// residency face). `None` when the posture is off — the probe's
    /// honest "not armed" answer, not a zero.
    #[must_use]
    pub fn shared_store_mapped_bytes(&self) -> Option<u64> {
        self.mapped_pool
            .as_ref()
            .map(dartq_engine::MappedContentPool::mapped_bytes)
    }

    /// Bytes the shared mapped pool holds in total (distinct contents once)
    /// — the pooled heap's deduplicated footprint under the pooled
    /// posture. `None` when [`SessionRuntime::pooled_mapped_store`] is off.
    #[must_use]
    pub fn shared_store_bytes(&self) -> Option<u64> {
        self.mapped_pool
            .as_ref()
            .map(dartq_engine::MappedContentPool::len_bytes)
    }

    /// Turn-start debounce check; true when a save was attempted.
    #[must_use]
    pub fn flush_if_due(&mut self, now: Instant) -> bool {
        if self.snapshot.flush_if_due(now) {
            self.save_generation();
            true
        } else {
            false
        }
    }

    /// When the pending debounced save comes due: the main loop bounds its
    /// idle receive by this, so a daemon left idle wakes at the deadline and
    /// saves instead of blocking forever. `None` when the sink is clean —
    /// the receive blocks until the next frame.
    #[must_use]
    pub fn flush_deadline(&self) -> Option<Instant> {
        self.snapshot.deadline()
    }

    /// One read task's execution: the requests partition into per-view
    /// groups (base first — on the default context its analysis also feeds
    /// the publish diff — then one group per agent in first-appearance
    /// order), and each group materializes its view onto the task's context
    /// engine and analyzes once. When a base write applied but no default
    /// base request rides a default-context read, a zero-request base
    /// analysis still runs so the publish diff drains. A context whose
    /// serve-early turn owes its settle ([`Session::settle_owed`]) runs the
    /// owed full turn here — its attached asks answer from that turn,
    /// unmarked — whatever the context's publish duty.
    fn read_turn(&mut self, mut pending: PendingRead, turn: &mut Turn) {
        // The settle a serve-early turn deferred (#4297): this read is its
        // drain point. The owed full turn answers the requests that landed
        // on it (the wire flag is a latency opt-in best-effort, never a
        // semantic fork), so the early gate is not offered them — stripping
        // the flag routes them through the ordinary full path, whose
        // answers are unmarked and whose analysis settles. The debt leaves
        // the set here and is restored below if the turn cannot deliver.
        let settle_owed = self.settle_owed.remove(&pending.context);
        if settle_owed {
            for (_, request) in &mut pending.requests {
                if let Request::Analyze { serve_early, .. } = request {
                    *serve_early = false;
                }
            }
        }
        let mut groups: Vec<ViewGroup> = Vec::new();
        for (id, request) in pending.requests {
            let agent = request.agent().map(str::to_owned);
            match groups.iter_mut().find(|(group, _)| *group == agent) {
                Some((_, requests)) => requests.push((id, request)),
                None => groups.push((agent, vec![(id, request)])),
            }
        }
        // Base first (stable): its analysis runs on the base-resident engine
        // and feeds the publish diff before any agent wear flips content.
        groups.sort_by_key(|(agent, _)| agent.is_some());

        // The publish diff drains only through the default context's base
        // group. A read task that exists for that diff alone — the sweep's
        // first analysis, a write-riding read whose requests all cancelled —
        // still runs its base analysis once; reads on other contexts have
        // no publish duty.
        let has_base = groups.iter().any(|(agent, _)| agent.is_none());
        let publishes_here = pending.context == self.default_context;
        // Set when a containment below left this context's due publish diff
        // undrained — the #1310 fallback's scheduling condition.
        let mut publish_panicked = false;
        // The zero-request base analysis runs for three reasons: the read
        // exists for the publish diff alone, a due diff needs the analysis a
        // request-carrying read will not provide, or the context owes the
        // settle a serve-early turn deferred (#4297) and no base request
        // rides the read to carry it. The publish reasons are the default
        // context's alone; the settle debt is any context's.
        let base_due = publishes_here && (groups.is_empty() || (self.publishes_due && !has_base));
        if base_due || (settle_owed && !has_base) {
            let context = pending.context;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.run_group(context, None, Vec::new(), turn);
            }));
            if let Ok(()) = outcome {
                // `Ok` covers two cases. A completed drain cleared
                // `publishes_due` at the publish plan, so a scheduled
                // fallback retry is superseded. A quit-cancelled
                // analysis (`analyze_with_lints` → `Err(Cancelled)`)
                // also returns `Ok` — WITHOUT running the plan — so the
                // due flags stay set here: on quit the shutdown ladder
                // ends the session anyway, and keeping the diff honest
                // is what a future non-quit cancel source needs for the
                // #1310 retry to fire.
                if publishes_here && !self.quit.is_cancelled() {
                    self.publishes_due = false;
                    self.publish_retry = None;
                }
            } else {
                eprintln!("dartq-daemon: base analysis panicked; the next intake retries it");
                self.note_plugin_path_panic(context, None);
                self.restore_base_view_contained();
                // Still due ⇔ the plan never ran: the diff is genuinely
                // deferred (a panic after it would not be).
                publish_panicked = publishes_here && self.publishes_due;
            }
        }

        // Containment is per group (#690): a panicking group answers its
        // own requests `INTERNAL_ERROR` and hands the next group a
        // restored base view; the turn's remaining groups still analyze
        // and answer. One group's panic — engine or plugin — never
        // converts the rest of the turn into internal errors or defers
        // the publish diff.
        for (agent, requests) in groups {
            let ids: Vec<RequestId> = requests.iter().map(|(id, _)| id.clone()).collect();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.run_group(pending.context, agent.as_deref(), requests, turn);
            }));
            if outcome.is_err() {
                eprintln!("dartq-daemon: analysis panicked; answering the group internal error");
                Self::answer_panicked(turn, ids);
                self.note_plugin_path_panic(pending.context, agent.as_deref());
                self.restore_base_view_contained();
                // The base group feeds the publish diff: a panic before its
                // plan leaves the due diff deferred — the same fallback
                // shape as the zero-request arm above.
                if pending.context == self.default_context && agent.is_none() && self.publishes_due
                {
                    publish_panicked = true;
                }
            }
        }

        // A settle owed but not delivered — a contained panic or a
        // cancelled analysis left the context unsettled — stays owed: the
        // next read on the context retries it (#4297).
        if settle_owed && !self.settled.contains(&pending.context) {
            self.settle_owed.insert(pending.context);
        }

        // The contained-panic fallback (#1310): a containment that deferred
        // the due publish diff schedules the one self-driven retry turn, so
        // the diff drains even when no further client input ever comes.
        if publish_panicked {
            self.schedule_publish_retry();
        }
    }

    /// Answers a panicking group's ids `INTERNAL_ERROR` (the catch
    /// boundary's degraded answer).
    fn answer_panicked(turn: &mut Turn, ids: Vec<RequestId>) {
        for id in ids {
            turn.answers.push((
                id,
                Err(SessionError::Internal(
                    "internal error: analysis panicked".into(),
                )),
            ));
        }
    }

    /// The contained-panic fallback's scheduler (#1310): one deferred retry
    /// turn after a containment left the default context's due publish
    /// diff undrained. At most one retry is ever pending, and a retry that
    /// was itself contained (`publish_retry_blocked`) schedules nothing
    /// until the next applied write lifts the stop — a deterministically
    /// panicking corpus must not churn self-driven re-analyses.
    fn schedule_publish_retry(&mut self) {
        if self.publish_retry.is_some() || self.publish_retry_blocked {
            return;
        }
        self.publish_retry = Some(Instant::now() + PUBLISH_RETRY_DELAY);
    }

    /// Fires the deferred publish retry once it is due (`now` past the
    /// scheduled instant): the default context's publish-carrying read
    /// re-enqueues and drains, so a session that staged everything in the
    /// turn whose analysis panicked still publishes with NO further client
    /// input. Staged residue left by a contained write apply re-arms with
    /// it ([`Self::service`]'s intake invariant), so the retry's read
    /// analyzes the post-edit state it publishes. The main loop calls this
    /// every iteration next to
    /// [`Self::complete_fix`] and bounds its idle receive by
    /// [`Self::publish_retry_deadline`], so a quiet session wakes for the
    /// retry — no timer thread. `None` (a no-op) while nothing is scheduled
    /// or the deadline has not passed.
    ///
    /// The retry is one-shot per event: its own containment must not
    /// reschedule, so the ladder's stop engages across the drain and stays
    /// engaged when the diff is still due afterwards — one stderr line
    /// marks the degrade back to the next-intake behavior (bounded: one
    /// line per cycle, never per file). A drain that succeeded — here or
    /// through earlier intake — supersedes the retry instead.
    #[must_use]
    pub(crate) fn retry_deferred_publish(&mut self, now: Instant) -> Option<Turn> {
        let deadline = self.publish_retry?;
        if now < deadline {
            return None;
        }
        self.publish_retry = None;
        // A containment inside this drain must not schedule a fresh retry:
        // the stop engages across the drain and lifts only on success.
        self.publish_retry_blocked = true;
        self.ensure_read(self.default_context, Tier::Normal);
        let turn = self.service();
        if self.publishes_due {
            eprintln!(
                "dartq-daemon: the deferred publish retry was contained again; \
                 further self-driven retries wait for the next content change"
            );
        } else {
            self.publish_retry_blocked = false;
        }
        Some(turn)
    }

    /// The deferred publish retry's deadline (the contained-panic fallback):
    /// the main loop folds it into its idle-receive bound next to the fix
    /// budget and the snapshot debounce, so a session left quiet after a
    /// containment still wakes to retry. `None` while nothing is scheduled —
    /// the receive blocks freely.
    #[must_use]
    pub(crate) fn publish_retry_deadline(&self) -> Option<Instant> {
        self.publish_retry
    }

    /// One view group's analysis and answers: `agent = None` is the base
    /// view (on the default context its analysis also drains the publish
    /// diff); `Some(agent)` wears that agent's overlay onto `context`'s
    /// engine before analyzing and never publishes.
    fn run_group(
        &mut self,
        context: ContextId,
        agent: Option<&str>,
        requests: Vec<(RequestId, Request)>,
        turn: &mut Turn,
    ) {
        #[cfg(test)]
        assert!(!crate::probe::take_read_panic(), "test-armed read panic");
        let mut overlay_paths: Vec<PathBuf> = Vec::new();
        if let Some(agent) = agent {
            if !self.has_agent(agent) {
                // Cleared between intake and the drain: a cleared view is an
                // unknown one — fail loud instead of silently answering base.
                for (id, _) in requests {
                    turn.answers.push((
                        id,
                        Err(SessionError::InvalidParams(format!(
                            "unknown agent_id: {agent}"
                        ))),
                    ));
                }
                return;
            }
            self.wear(context, agent);
            overlay_paths = self.agents[agent].files.keys().cloned().collect();
        } else {
            // Structural guard: the base group analyzes the base-resident
            // engine (a no-op whenever nothing is worn — the normal shape,
            // since base groups sort first).
            self.restore_base_view();
        }

        // The serve-early opt-in (#4268): a base group made entirely of
        // serve-early file asks, on a context whose workspace has not
        // settled, runs the engine's file-aim turn — the aims' libraries
        // recompute while every other dirty library waits for the settle —
        // and answers with the may-precede-settle marker. The turn is a
        // pure read: it never runs the publish plan, so a due publish diff
        // stays due and the baseline is untouched — the next full turn
        // drains it exactly as if this ask had never arrived. A settled
        // context takes the ordinary path below — the same answer, minus
        // the marker — and every other shape (a directory aim, an
        // unresolvable file, a mixed group) falls back to today's full
        // turn, unmarked: the opt-in is best-effort latency, never a
        // semantic fork.
        if let Some(aims) = self.serve_early_aims(context, agent, &requests) {
            self.run_serve_early_group(context, aims, requests, turn);
            // The early turn never settles the context, so the full turn
            // this ask deferred is always owed — publish plan included. The
            // debt is recorded as state: the old re-queue guard ("only
            // while unsettled") was vacuous here (an early-group context is
            // never settled), and a request-carrying read cannot announce
            // "this is the settle turn" on its own — under continuous
            // intake the attached asks re-entered the early gate forever.
            // Re-queueing the read keeps the settle's cadence: the next
            // drain — a warm tick's or the next intake's — runs the owed
            // full turn via [`Self::read_turn`]'s debt arm.
            self.settle_owed.insert(context);
            self.ensure_read(context, Tier::Normal);
            return;
        }

        // The warm-turn answer cache (#4240): a base group whose every
        // request is a rendered analyze the cache holds under the current
        // epoch answers without the engine turn — the whole-library
        // replay revalidation a quiet tree pays for nothing. Serving is
        // gated (a hosted plugin set makes the base analysis's cycle an
        // observable of its own, a due publish diff needs the analysis);
        // storing is not — an edit turn's fresh answer arms the very
        // state it answered, so the first quiet turn after it serves.
        // Any miss takes today's full path for the whole group.
        let answer_cacheable = agent.is_none() && self.plugins.is_empty();
        let answer_keys: Vec<Option<AnswerKey>> = if answer_cacheable {
            requests
                .iter()
                .map(|(_, request)| answer_key(context, request))
                .collect()
        } else {
            Vec::new()
        };
        if answer_cacheable && !self.publishes_due {
            let epoch = self.answer_epoch;
            if let Some(served) = self.cached_answers(context, epoch, &requests) {
                turn.answers.extend(served);
                return;
            }
        }

        let Ok(diagnostics) = self.analyze_with_lints(context, &[]) else {
            for (id, _) in requests {
                turn.answers.push((id, Err(SessionError::Cancelled)));
            }
            return;
        };
        // The crash anchor at cycle entry: the published state the plugins
        // answer against, resolved before any publish touches the baseline.
        // The scan runs only when a plugin set exists; the empty set's
        // cycle pays one emptiness check. A session that has published
        // nothing yet falls back to the first analyzed file inside
        // [`Self::weave_plugins`] — a startup-dead sidecar must still
        // surface its crash row.
        let anchor = if self.plugins.is_empty() {
            None
        } else {
            self.published.keys().copied().min()
        };
        // The one conversion pass per group (the engine→wire shape change is
        // the expensive half — #347's convert-once discipline, per view):
        // the publish plan and the analyze entries share it. Engine rows
        // only — plugin rows convert in the merge step below.
        let converted: Vec<Option<wire::Diagnostic>> = diagnostics
            .iter()
            .map(|diagnostic| self.convert(context, diagnostic))
            .collect();
        let is_base = context == self.default_context && agent.is_none();
        // Core publish first: the engine rows stage with zero plugin
        // interaction — no lock, no pipe, no wait shared with plugin IO.
        // The plugin merge step can only add to what this staged.
        if is_base {
            self.publish_plan(&diagnostics, &converted, turn);
        }
        // `dartq/analyze` answers render at the drain through the shared
        // CLI document builder (`commands::analyze_answer`), which imposes
        // the CLI's severity-first order itself over the raw set — no
        // pre-shaped pull entries ride the drain anymore (#2657); the
        // conversion above feeds the publish face alone. The workspace
        // advisory (#741) keeps its channels: the session-start push and
        // the config-input sweep's republish — its row no longer leads
        // the machine pull, matching the CLI face (the advisory prints on
        // the human stream there, never in the lon document).
        let agent_changed: Option<Vec<(PathBuf, u64)>> = agent.map(|agent| {
            self.agents[agent]
                .files
                .iter()
                .map(|(path, file)| (path.clone(), file.set_at()))
                .collect()
        });
        // The plugin merge, ahead of the answers when this group carries
        // them: the core publish is staged above (zero plugin interaction
        // shared its latency), and the weave's findings — engine-shaped
        // through the same conversion the one-shot CLI face applies — join
        // the analyze answers' row set beside the crash rows, so a one-shot
        // `dartq/analyze` ask renders the plugin rows the cold face renders.
        // The bounded per-plugin drain prices the answers' latency exactly
        // as `dart analyze` prices its own plugin merge; the publish face
        // stages its wire rows below, appended after the engine rows.
        let plugin_rows: Vec<Diagnostic> = if self.carries_plugins(context, agent) {
            let (answer_rows, findings, crashes) =
                self.weave_plugins(context, anchor, &diagnostics);
            self.publish_plugin_rows(context, findings, crashes, turn);
            answer_rows
        } else {
            Vec::new()
        };
        let changes = commands::Changes::new(&self.changed, agent_changed);
        // Disjoint field borrows: runtime (read), workspace_root/changed
        // (read), symbols (read — the table is mutex-guarded; the full-tier
        // writers answer on this thread inside the fan-out).
        // Invariant: the read task's context is session-lived, so the state lookup cannot miss.
        let engine = self
            .runtime
            .context_state(context)
            .expect("the read task's context lives for the session");
        let drain = commands::Drain {
            engine,
            root: &self.workspace_root,
            sdk_root: &self.sdk_root,
            diagnostics: &diagnostics,
            plugin_rows: &plugin_rows,
            changes: &changes,
            cursor: self.cursor,
            advisory: self.workspace_advisory.as_ref(),
            package_stamp: self.package_stamp.as_ref(),
            overlay_paths: &overlay_paths,
            symbols: &self.symbols,
            serve_early: false,
        };
        let answers_before = turn.answers.len();
        Self::answer_requests(&drain, requests, &mut turn.answers);
        // The full path's answers re-arm the cache (#4240): every
        // cacheable shape this group answered stores under the epoch as it
        // stands now — writes apply and universes rebuild ahead of the
        // read arm on this same thread, so an edit turn stores the very
        // state it just answered and the next quiet turn serves it. A
        // plugin-bearing group never caches (its cycle is an observable of
        // its own), so the plugin rows can never freeze in an answer.
        if answer_cacheable {
            self.store_answers(
                self.answer_epoch,
                &answer_keys,
                &turn.answers[answers_before..],
            );
        }
    }

    /// The serve-early turn's aim set (#4268): `Some` when this group may
    /// answer before the workspace settles — the base view, the context
    /// unsettled, and every request an opt-in ask whose `.dart` targets
    /// are resident — `None` otherwise, which is today's full turn,
    /// unmarked.
    ///
    /// A due publish diff does not block the early path: the serve-early
    /// turn is a pure read — it never runs the publish plan, so the diff
    /// stays due for the next full turn exactly as if this ask had never
    /// arrived. The marker is the client's signal that the workspace,
    /// not the asked files, is what remains unanalyzed.
    ///
    /// Each aim resolves through the same table the engine's file-aim turn
    /// reads, and an unresolvable target (a skipped, excluded, or unseen
    /// path) falls back to the full turn rather than answering without it:
    /// the opt-in buys latency, never a different row set. The same rule
    /// covers a path-less ask (the whole workspace by the shared
    /// `default_target` rule — a session-flag intake can hand one a
    /// `serve_early` the parse-level guard never saw, #4297) and a path
    /// with no standing library: a refused batch's ceiling anchor (an id,
    /// never content or residency), or a context that has not analyzed its
    /// workspace yet — the aim the engine's slice would honor cannot be
    /// promised before formation, and a first ask has nothing settled to
    /// beat, so the group takes the full turn itself, unmarked and
    /// settling. A non-`.dart` file target cannot move the answer (the
    /// shared `covered` rule emits no row for it) and therefore neither
    /// joins nor blocks the aim — the same rule the cold CLI's file-aim
    /// derivation applies.
    fn serve_early_aims(
        &self,
        context: ContextId,
        agent: Option<&str>,
        requests: &[(RequestId, Request)],
    ) -> Option<Vec<FileId>> {
        if agent.is_some() || self.settled.contains(&context) {
            return None;
        }
        let engine = self.engine(context);
        let files = engine.file_table();
        let mut aims = Vec::new();
        for (_, request) in requests {
            let Request::Analyze {
                targets,
                serve_early: true,
                ..
            } = request
            else {
                return None;
            };
            if targets.is_empty() {
                return None;
            }
            for target in targets {
                match target {
                    // A directory aim's covered set spans whole libraries:
                    // no per-file slice exists, so the group takes the
                    // full turn.
                    dartq_commands::analyze::Target::Dir(_) => return None,
                    dartq_commands::analyze::Target::File(path)
                        if path.extension().is_none_or(|ext| ext != "dart") => {}
                    dartq_commands::analyze::Target::File(path) => {
                        let file = files.try_file_id(path)?;
                        engine.library_of(file)?;
                        aims.push(file);
                    }
                }
            }
        }
        aims.sort_unstable();
        aims.dedup();
        (!aims.is_empty()).then_some(aims)
    }

    /// One serve-early group's turn (#4268): the file-aim analysis, then
    /// the group's answers from it — every one carrying the marker and
    /// nothing else. No publish plan drains (no diff was due; a partial
    /// row set must never enter the baseline), the plugin weave never runs
    /// (its rows are workspace-wide observables a settled turn owns), and
    /// the warm-turn answer cache neither serves nor stores this group:
    /// the early path returns before the cache is consulted, so the marked
    /// bytes structurally never enter it (#4297). The context stays
    /// unsettled: the libraries outside the aim remain dirty for the full
    /// turn the settle debt owes — exactly what the marker announces to
    /// the client.
    fn run_serve_early_group(
        &mut self,
        context: ContextId,
        aims: Vec<FileId>,
        requests: Vec<(RequestId, Request)>,
        turn: &mut Turn,
    ) {
        let Ok(diagnostics) = self.analyze_with_lints(context, &aims) else {
            for (id, _) in requests {
                turn.answers.push((id, Err(SessionError::Cancelled)));
            }
            return;
        };
        let changes = commands::Changes::new(&self.changed, None);
        // Disjoint field borrows: runtime (read), workspace_root/changed
        // (read), symbols (read — the table is mutex-guarded).
        // Invariant: the read task's context is session-lived, so the state lookup cannot miss.
        let engine = self
            .runtime
            .context_state(context)
            .expect("the read task's context lives for the session");
        let drain = commands::Drain {
            engine,
            root: &self.workspace_root,
            sdk_root: &self.sdk_root,
            diagnostics: &diagnostics,
            plugin_rows: &[],
            changes: &changes,
            cursor: self.cursor,
            advisory: self.workspace_advisory.as_ref(),
            package_stamp: self.package_stamp.as_ref(),
            overlay_paths: &[],
            symbols: &self.symbols,
            serve_early: true,
        };
        Self::answer_requests(&drain, requests, &mut turn.answers);
    }

    /// The group's analysis: the engine turn plus the resident files' lint
    /// rows (#355) — memoized (#772), so a quiet turn parses only the
    /// turn's changed files — joined before the caller's severity-first
    /// sort so the answers keep the CLI analyze face's order. The context
    /// engine is borrowed mutably through `runtime` directly so the memo
    /// field borrows disjointly.
    ///
    /// `targets` slices the engine turn to the file-aim's libraries
    /// (#4268's serve-early turn); the lint stage still walks every
    /// resident library (memoized — a settled workspace's rows are cache
    /// hits), and the caller's `covered` filter keeps only the aim files'
    /// rows. The engine analysis is the expensive half and is scoped;
    /// the lint pass is parallel and memo-hit dominated, so the targeted
    /// turn's cost is the aim's libraries, not the workspace's. An empty
    /// set is the full turn.
    fn analyze_with_lints(
        &mut self,
        context: ContextId,
        targets: &[FileId],
    ) -> Result<Vec<Diagnostic>, Cancelled> {
        let mut diagnostics = self.analyze_with_targets(context, targets)?;
        let lint_roots = [self.workspace_root().to_path_buf()];
        // Invariant: session contexts are opened at assembly and never closed, so the
        // state lookup cannot miss.
        let engine = self
            .runtime
            .context_state_mut(context)
            .expect("session contexts live for the session");
        diagnostics.extend(dartq_commands::lints::analyze_lints(
            engine,
            &lint_roots,
            &mut self.lint_memo,
        ));
        Ok(diagnostics)
    }

    /// The plugin weave (#471 phase B) for the publish-bearing group: the
    /// plugins feed once per base analysis — the editor's view — never per
    /// agent view or forked context. Runs strictly after the core publish
    /// plan and the group's answers are built (the caller's ordering): the
    /// cycle's bounded per-plugin drain is the merge step's wait, never the
    /// core path's. Returns the cycle's findings resolved onto resident
    /// files and the cycle's crash rows as engine-shaped [`Diagnostic`]s —
    /// both are plain data here; the caller layers them onto the baseline
    /// ([`Self::publish_plugin_rows`]). The engine rows the plugins fed are
    /// [`engine_rows`]; a crash reported before anything has published is
    /// anchored by the weave at the first analyzed file (below), so a
    /// sidecar that dies at startup still surfaces its one row on a
    /// workspace that would otherwise never publish. Contained a
    /// level finer than the group (#690): this is the group's only
    /// plugin-row exposure, so a panic here is attributable and penalizes
    /// immediately — the group's engine rows have already converted,
    /// published, and answered. The skipped cycle's rows re-feed on the
    /// next cycle; a crash recorded by the penalty surfaces there through
    /// the normal one-shot path.
    fn weave_plugins(
        &mut self,
        context: ContextId,
        anchor: Option<FileId>,
        engine_rows: &[Diagnostic],
    ) -> (
        Vec<Diagnostic>,
        Vec<plugins::PluginFinding>,
        Vec<Diagnostic>,
    ) {
        // Direct field access (not `self.engine`): the plugins' mutable
        // borrow and the engine's read must stay disjoint field borrows.
        // Invariant: the read task's context is session-lived, so the lookup cannot miss.
        let engine = self
            .runtime
            .context_state(context)
            .expect("the read task's context lives for the session");
        // The loaded options set the per-directory `plugins:` semantics
        // resolve against: every distinct options file under the analyzed
        // workspace (the workspace root's plus the package roots'), deduped
        // by file path — the same candidate set the analyze face builds.
        let root = self.workspace_root().to_path_buf();
        let mut candidates: Vec<&Path> = vec![root.as_path()];
        for package in engine.packages().iter() {
            if package.root.starts_with(&root) {
                candidates.push(package.root.as_path());
            }
        }
        let mut seen = rustc_hash::FxHashSet::default();
        let governing: Vec<&dartq_engine::analysis_options::AnalysisOptions> = candidates
            .into_iter()
            .filter_map(|dir| engine.options_for_root(dir))
            .filter(|options| seen.insert(options.file_path.clone()))
            .collect();
        // The cycle context: the analyzed set (the context's resident
        // libraries — the files the plugin's rules run over), the staged
        // documents' unsaved text (the upstream `_overlayState` face —
        // plugin_manager.dart — pushed so rules parse the edited view,
        // never stale disk bytes), and the governing root options file
        // (the `plugins:` rule configs). The enumeration runs only when a
        // plugin set exists; the vec build is the per-cycle cost of
        // hosting rules. The first analyzed file doubles as the fallback
        // crash anchor: a plugin that dies before anything has published
        // (a sidecar that fails to compile or start reports through
        // exactly this path) must still surface its one crash row, so it
        // anchors at a real analyzed file instead of waiting for a
        // publish that a clean workspace may never produce.
        let mut first_analyzed: Option<FileId> = None;
        let analyzed: Vec<String> = engine
            .libraries()
            .into_iter()
            .flat_map(|(_, files)| files)
            .filter_map(|file| {
                if first_analyzed.is_none() {
                    first_analyzed = Some(file);
                }
                engine
                    .file_table()
                    .path(file)
                    .map(|path| path.to_string_lossy().into_owned())
            })
            .collect();
        let anchor = anchor.or(first_analyzed);
        let overlays = self.plugin_overlays();
        // The weave-feed probe: tests read back exactly the overlay set the
        // cycle was handed (the `CycleContext.overlays` face's evidence).
        #[cfg(test)]
        crate::probe::record_weave_overlays(&overlays);
        // The T4 reverse-query server: the plugins' `request/query` pulls
        // answer against this context's engine view — the same analyzed
        // state the cycle's findings resolve against.
        let query_server = |query: &dartq_plugin::PendingQuery| plugins::serve_query(engine, query);
        let cycle_context = plugins::CycleContext {
            analyzed: &analyzed,
            overlays: &overlays,
            governing_options: &governing,
            query_server: Some(&query_server),
        };
        let woven = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            assert!(
                !crate::probe::take_weave_panic(),
                "test-armed plugin weave panic"
            );
            let cycle =
                self.plugins
                    .cycle(engine_rows, engine.file_table(), anchor, &cycle_context);
            let resident = |file: FileId| {
                let index = engine.line_index(file)?;
                let text = engine.content(file)?;
                // Invariant: the read layer decodes content lossily, so the bytes are
                // valid UTF-8 (engine read-layer contract).
                Some((
                    index,
                    std::str::from_utf8(text).expect("engine content is valid UTF-8"),
                ))
            };
            let findings = plugins::resolve_findings(
                &cycle.findings,
                engine.file_table(),
                resident,
                &governing,
            );
            // The answer face's rows: the same engine-shape conversion the
            // one-shot CLI face applies (`dartq_commands::plugins`), so a
            // rendered `dartq/analyze` answer's plugin rows match the cold
            // face's byte for byte — crashes ride beside the findings,
            // unfiltered by any covered rule (the crash anchor may name any
            // analyzed file), exactly the cold face's merge contract.
            let answer_rows = dartq_commands::plugins::resolve_findings(
                &cycle.findings,
                engine.file_table(),
                resident,
                &governing,
            );
            let answer_rows = cycle.crashes.iter().cloned().chain(answer_rows).collect();
            (answer_rows, findings, cycle.crashes)
        }));
        if let Ok((answer_rows, findings, crashes)) = woven {
            (answer_rows, findings, crashes)
        } else {
            eprintln!("dartq-daemon: the plugin cycle panicked; this cycle's findings are skipped");
            self.penalize_plugins("a panic in the plugin cycle");
            (Vec::new(), Vec::new(), Vec::new())
        }
    }

    /// The cycle's plugin-overlay set (#1819): every agent-staged document's
    /// unsaved text — the staged table is the session's open/dirty-documents
    /// face, the same bytes `wear` pushes into the engine for an agent view.
    /// Upstream sends the same thing: the server's whole `_overlayState`
    /// (`AnalysisUpdateContentParams`, `plugin_manager.dart`) so plugin rules
    /// parse the client's edited view, never stale disk bytes — the base
    /// view's engine still analyzes disk, which is exactly why the plugin
    /// push needs the staged text.
    ///
    /// One entry per staged path. Two agents can stage the same path: the
    /// later `set_at` cursor wins — the same last-wins resolution the write
    /// stage applies to a same-path re-stage (`Self::stage`). Staged bytes
    /// canonicalize through [`SourceText::canonical`] — one BOM strip, lossy
    /// decode — so the pushed text is byte-identical to what `wear` pushes
    /// into the engine (and to the residency text once the same content
    /// commits). Sorted by path: the runtime's config dedup compares the
    /// wire params verbatim, so a hash-order build would re-push on every
    /// cycle. Bounded by the intake caps (`MAX_OVERLAY_TOTAL_BYTES`); the
    /// per-file span gate (`MAX_SOURCE_BYTES`) cannot trip — staged files
    /// cap at 64 MiB. `cycle_config` restricts the set to the analyzed
    /// files downstream. Empty when nothing is staged.
    fn plugin_overlays(&self) -> Vec<(String, String)> {
        if self.agents.is_empty() {
            return Vec::new();
        }
        let mut staged: FxHashMap<&Path, &OverlayEntry> = FxHashMap::default();
        for overlay in self.agents.values() {
            for (path, file) in &overlay.files {
                // Tombstones carry no text to parse — the plugin cycle
                // sees the path's removal through the base view's own
                // staging, never through a staged-buffer push.
                if file.content().is_none() {
                    continue;
                }
                staged
                    .entry(path.as_path())
                    .and_modify(|held| {
                        if file.set_at() > held.set_at() {
                            *held = file;
                        }
                    })
                    .or_insert(file);
            }
        }
        let mut overlays: Vec<(String, String)> = staged
            .into_iter()
            .map(|(path, file)| {
                let bytes = file
                    .content()
                    .expect("tombstones are skipped at collection");
                (
                    path.to_string_lossy().into_owned(),
                    SourceText::canonical(bytes).as_str().to_owned(),
                )
            })
            .collect();
        overlays.sort_by(|a, b| a.0.cmp(&b.0));
        overlays
    }

    /// The core publish plan: the engine rows stage into the turn with zero
    /// plugin interaction — the core-first publish invariant's first half.
    /// The diff drains here: future writes re-arm it. Plugin rows are never
    /// this plan's input; the merge step ([`Self::publish_plugin_rows`])
    /// adds them after.
    fn publish_plan(
        &mut self,
        diagnostics: &[Diagnostic],
        converted: &[Option<wire::Diagnostic>],
        turn: &mut Turn,
    ) {
        let engine_rows =
            diagnostics
                .iter()
                .zip(converted.iter())
                .filter_map(|(diagnostic, converted)| {
                    converted.clone().map(|row| (diagnostic.file, row))
                });
        turn.publishes
            .extend(self.plan_publishes(engine_rows.collect()));
        self.publishes_due = false;
        // The diff drained: a scheduled fallback retry is superseded.
        self.publish_retry = None;
    }

    /// The plugin merge step of the core-first publish: layers the cycle's
    /// plugin-originated rows onto the baseline the core plan just recorded.
    /// Runs strictly after [`Self::publish_plan`] and after the group's
    /// answers are built — the plugin cycle's waits live entirely inside
    /// [`Self::weave_plugins`], which the caller has already run, so nothing
    /// here can delay the core output.
    ///
    /// Per file, the additions append after the engine rows: the crash rows
    /// first (the position the engine vec gave them before the merge step
    /// existed), then the findings in merge order — plugin discovery order,
    /// offset-sorted within a plugin — each deduplicated on the T5 four-key
    /// against the file's published rows (the engine set the core plan
    /// staged and baselined), the crash rows, and each other. Findings enter
    /// the baseline; crash rows ride once ([`Self::is_engine_crash_row`] —
    /// they publish but never baseline, or every later clean cycle would
    /// republish the file to reconcile them away). A file the core plan
    /// already pushed this turn has its staged push extended (one push per
    /// file per turn); a file it did not push gets a fresh push carrying the
    /// file's full row set (the diagnostics push replaces the client's set).
    fn publish_plugin_rows(
        &mut self,
        context: ContextId,
        findings: Vec<plugins::PluginFinding>,
        crashes: Vec<Diagnostic>,
        turn: &mut Turn,
    ) {
        if findings.is_empty() && crashes.is_empty() {
            return;
        }
        // The crash rows ride the engine conversion (source `dartq`), the
        // same pass the engine rows took.
        let crash_rows: Vec<(FileId, wire::Diagnostic)> = crashes
            .into_iter()
            .filter_map(|crash| self.convert(context, &crash).map(|row| (crash.file, row)))
            .collect();
        // The merge's engine side: every touched file's published rows (the
        // engine set the core plan staged and baselined) plus the crash
        // rows — merge seeds its dedup set from exactly these and appends
        // the findings in its own merge order, so everything after a file's
        // published prefix is this step's addition.
        let mut touched: Vec<FileId> = findings
            .iter()
            .map(|finding| finding.file)
            .chain(crash_rows.iter().map(|(file, _)| *file))
            .collect();
        touched.sort_by_key(|file| file.index());
        touched.dedup();
        let engine_side = touched.iter().flat_map(|file| {
            self.published
                .get(file)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|row| (*file, row))
        });
        let merged = plugins::merge(engine_side.chain(crash_rows), findings);
        let mut per_file: FxHashMap<FileId, Vec<wire::Diagnostic>> = FxHashMap::default();
        for (file, row) in merged {
            per_file.entry(file).or_default().push(row);
        }
        // Staging runs in file-intern order; the core plan's own pushes stay
        // URI-sorted ahead of the fresh ones.
        let mut fresh: Vec<Publish> = Vec::new();
        for file in touched {
            let mut now = per_file.remove(&file).unwrap_or_default();
            let before_len = self.published.get(&file).map_or(0, Vec::len);
            let additions = now.split_off(before_len);
            if additions.is_empty() {
                continue;
            }
            let Some(path) = self.engine(self.default_context).file_table().path(file) else {
                continue;
            };
            let path = path.to_path_buf();
            let uri = uri::from_path(&path);
            // Findings persist in the baseline; crash rows ride once.
            let baseline_gains: Vec<wire::Diagnostic> = additions
                .iter()
                .filter(|row| !Self::is_engine_crash_row(row))
                .cloned()
                .collect();
            match turn.publishes.iter_mut().find(|staged| staged.uri == uri) {
                Some(staged) => staged.diagnostics.extend(additions),
                None => fresh.push(Publish {
                    uri,
                    diagnostics: self
                        .published
                        .get(&file)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .chain(additions)
                        .collect(),
                }),
            }
            self.published
                .entry(file)
                .or_default()
                .extend(baseline_gains);
        }
        fresh.sort_by(|a, b| a.uri.cmp(&b.uri));
        turn.publishes.extend(fresh);
    }

    /// One view group's request answering: the fan-out that makes reads
    /// parallel (#487). Every request answers from the same analyzed view —
    /// order-independent by construction — so the group's requests drain
    /// through a shared job queue across worker threads borrowing the view
    /// (`&Engine` and friends; the compile-time `Sync` assertion pins the
    /// contract). Full-verbosity faces write the short-id table, so they
    /// run on the session thread, in request order — id assignment stays
    /// drain-order deterministic. Answers reassemble into the group's
    /// request order regardless of completion order (the turn's answer
    /// sequence is a pinned shape). A single request (the common editor
    /// poll) skips the threads entirely; a panicking answer is contained
    /// per request (the shared view is `&`-read — a query panic cannot
    /// corrupt engine state, unlike the exclusive analysis phase, whose
    /// containment stays at the group boundary).
    fn answer_requests(
        drain: &commands::Drain<'_>,
        requests: Vec<(RequestId, Request)>,
        answers: &mut Vec<(RequestId, Result<AnswerPayload, SessionError>)>,
    ) {
        // Each slot owns its request id up front: a slot fills with its
        // answer below, and a slot a panicked worker emptied answers the
        // per-request internal error at the end (the id survives in the
        // slot either way).
        let mut slots: Vec<(RequestId, Option<Result<AnswerPayload, SessionError>>)> =
            Vec::with_capacity(requests.len());
        let mut parallel: Vec<(usize, Request)> = Vec::with_capacity(requests.len());
        for (id, request) in requests {
            if request.verbosity() == Verbosity::Full {
                slots.push((
                    id,
                    Some(commands::answer(drain, &request).map(AnswerPayload::Value)),
                ));
            } else {
                parallel.push((slots.len(), request));
                slots.push((id, None));
            }
        }
        // Dynamic work distribution: every worker drains the same queue
        // (query costs vary; static chunking would let one heavy face
        // dominate a chunk), and the session thread participates — at most
        // `workers - 1` threads spawn per group. A test-only exception (the
        // armed panic probe's group) leaves the queue to the spawned
        // workers: see below.
        if parallel.len() >= 2 {
            let workers = parallel.len().min(MAX_ANSWER_WORKERS);
            let (sender, receiver) = unbounded::<(usize, Request)>();
            // Invariant: the receiver lives to the end of the scope, so these sends cannot fail.
            for job in parallel {
                sender
                    .send(job)
                    .expect("the job receiver outlives the sends below");
            }
            drop(sender);
            let (results, worker_panicked) = thread::scope(|scope| {
                // Test-only arming posture (the probe module's contract): the
                // armed group's serving thread stays out of the job queue, so
                // its spawned workers certainly claim the armed job — the
                // serving thread could otherwise drain the whole queue before
                // any worker starts, and the trigger never fires on the
                // serving thread anyway. Every other group keeps the
                // production shape.
                #[cfg(test)]
                let armed_probe = answer_worker_panic_probe::armed_on_current_thread();
                let handles: Vec<_> = (1..workers)
                    .map(|_| {
                        let receiver = receiver.clone();
                        scope.spawn(move || {
                            Self::drain_jobs(
                                &receiver,
                                drain,
                                #[cfg(test)]
                                armed_probe,
                            )
                        })
                    })
                    .collect();
                #[cfg(test)]
                let drain_here = !armed_probe;
                #[cfg(not(test))]
                let drain_here = true;
                let mut results = if drain_here {
                    Self::drain_jobs(
                        &receiver,
                        drain,
                        #[cfg(test)]
                        false,
                    )
                } else {
                    Vec::new()
                };
                // A panic escapes the per-answer guard only outside it (the
                // receive loop itself). The join degrades instead of
                // propagating: the dead worker's claimed jobs stay unfilled
                // and answer internal errors below — one lost request per
                // claimed job, never a dead session.
                let mut worker_panicked = false;
                for handle in handles {
                    match handle.join() {
                        Ok(rows) => results.extend(rows),
                        Err(_) => worker_panicked = true,
                    }
                }
                (results, worker_panicked)
            });
            if worker_panicked {
                eprintln!(
                    "dartq-daemon: answer worker panicked; its claimed requests answer \
                     internal error"
                );
            }
            for (index, answer) in results {
                slots[index].1 = Some(answer.map(AnswerPayload::Value));
            }
        } else {
            for (index, request) in parallel {
                slots[index].1 = Some(commands::answer(drain, &request).map(AnswerPayload::Value));
            }
        }
        // Unfilled slots are exactly the jobs a panicked worker had claimed
        // (its results died with the thread): each answers its own
        // internal-error row, so every request keeps exactly one answer.
        answers.extend(slots.into_iter().map(|(id, answer)| {
            (
                id,
                answer.unwrap_or_else(|| {
                    Err(SessionError::Internal(
                        "internal error: the answer worker panicked".into(),
                    ))
                }),
            )
        }));
    }

    /// One answer worker: pulls jobs until the phase's queue empties, each
    /// answer panic-contained (a failed query answers `INTERNAL_ERROR` and
    /// the worker moves on — the shared view cannot have been corrupted by
    /// a `&`-read). `armed_probe_member` (tests only) marks a worker of the
    /// group the panic probe was armed for: only such workers consume the
    /// trigger, so a sibling group's fan-out can never fire (or steal) it.
    fn drain_jobs(
        receiver: &Receiver<(usize, Request)>,
        drain: &commands::Drain<'_>,
        #[cfg(test)] armed_probe_member: bool,
    ) -> Vec<(usize, Result<serde_json::Value, SessionError>)> {
        let mut results = Vec::new();
        for (index, request) in receiver {
            #[cfg(test)]
            if armed_probe_member {
                assert!(
                    !answer_worker_panic_probe::take(),
                    "test-armed answer worker panic"
                );
            }
            let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                commands::answer(drain, &request)
            }))
            .unwrap_or_else(|_| {
                eprintln!(
                    "dartq-daemon: answer worker panicked; answering the request internal error"
                );
                Err(SessionError::Internal(
                    "internal error: analysis panicked".into(),
                ))
            });
            results.push((index, answer));
        }
        results
    }

    /// True when this view group is the plugin-bearing one: the default
    /// context's base view — the only analysis the plugin weave (and thus a
    /// plugin's rows) rides. Agent views and forked contexts never see it.
    fn carries_plugins(&self, context: ContextId, agent: Option<&str>) -> bool {
        context == self.default_context && agent.is_none() && !self.plugins.is_empty()
    }

    /// One panic on the plugin-bearing group (#690's repeat-offender
    /// ladder): counted toward `PLUGIN_PANIC_LIMIT`, never reset — the
    /// transport's restart budget never resets either, and a
    /// panic that recurs is deterministic enough to re-fire every cycle.
    /// At the limit the whole plugin set is disabled for the session: the
    /// group-level containment bounds each panic to its own group, this is
    /// the session-level answer to one that keeps coming back. The panic
    /// may be the engine's, not a plugin's — with attribution below group
    /// granularity unavailable cheaply, disabling the set is the accepted
    /// conservative posture (the audit's fallback trigger).
    fn note_plugin_path_panic(&mut self, context: ContextId, agent: Option<&str>) {
        if !self.carries_plugins(context, agent) {
            return;
        }
        self.plugin_path_panics = self.plugin_path_panics.saturating_add(1);
        if self.plugin_path_panics >= PLUGIN_PANIC_LIMIT {
            self.penalize_plugins(&format!("{PLUGIN_PANIC_LIMIT} repeated analysis panics"));
        }
    }

    /// Disables the plugin set for the session: each live plugin drops
    /// kill-only (the restart-budget-exhaustion posture) and emits its
    /// one-shot `dartq/plugin_crashed` row on the next cycle through the
    /// crash machinery — anchored at the first published file or analyzed
    /// file, never repeated. Logged once; later calls find nothing live.
    fn penalize_plugins(&mut self, cause: &str) {
        if self.plugins.disable_for_session(cause) {
            eprintln!("dartq-daemon: every plugin disabled for the session: {cause}");
        }
    }

    /// The post-panic base restore, contained (the module's containment
    /// contract): the engine state is untrusted at this point, so a restore
    /// that itself panics must not escape the turn and kill the remaining
    /// groups — it is logged and the turn moves on.
    fn restore_base_view_contained(&mut self) {
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.restore_base_view()));
        if outcome.is_err() {
            eprintln!("dartq-daemon: the post-panic base restore panicked; continuing without it");
        }
    }

    /// Restores the worn context's base view after agent wear: sets every
    /// worn path's base content back (or removes an agent-introduced path)
    /// and applies the barrier, so captures and publishes read a
    /// base-resident engine. The cascade is invalidation only — the next
    /// analysis recomputes.
    fn restore_base_view(&mut self) {
        let Some((context, worn)) = self.worn.take() else {
            return;
        };
        let engine = self.engine_mut(context);
        for (path, base) in &worn {
            match base {
                WornBase::Content(bytes) => {
                    engine.set_content(path, bytes);
                }
                // Reachable only on the post-panic unwind path (a panic
                // between the wear's set_content and the intern completing);
                // containment, not silence: the normal path cannot get here.
                WornBase::Absent => {
                    let _ = engine.remove_file(path);
                }
            }
        }
        let mut rejections = Vec::new();
        engine.apply_pending(&mut rejection_collector(&mut rejections));
        self.note_rejections(rejections);
    }

    /// Wears one agent's overlay onto `context`'s engine: restores whatever
    /// a previous group of this turn left worn (the barrier makes that
    /// context's engine base-resident again — captures below always read
    /// true base bytes, never a previous agent's content), then captures
    /// each overlaid path's base bytes and sets the agent's content. The
    /// pending ops apply at the group's analyze.
    fn wear(&mut self, context: ContextId, agent: &str) {
        self.restore_base_view();
        let Some(overlay) = self.agents.get(agent) else {
            return;
        };
        let mut worn: Vec<(PathBuf, WornBase)> = Vec::with_capacity(overlay.files.len());
        let mut rejections = Vec::new();
        // Disjoint field borrows: agents (read) and runtime (mutate).
        // Invariant: session contexts are opened at assembly and never closed, so the
        // state lookup cannot miss.
        let engine = self
            .runtime
            .context_state_mut(context)
            .expect("session contexts live for the session");
        // The captures below must read resident base bytes, so anything
        // still pending lands first. The scheduler drains writes before
        // reads and `apply_overlay` applies at its task, so the queue is
        // empty here in normal flow — the barrier keeps the capture site
        // correct on its own (an empty queue is a cheap no-op), and a base
        // edit that legitimately landed underneath can never be flushed
        // out by the restore.
        engine.apply_pending(&mut rejection_collector(&mut rejections));
        for (path, file) in &overlay.files {
            // Capture before this path's own mutation; earlier paths'
            // ops only pend, so the resident content is still the base.
            let base = match engine
                .file_table()
                .try_file_id(path)
                .and_then(|file| engine.content(file))
            {
                Some(bytes) => WornBase::Content(bytes.to_vec()),
                None => WornBase::Absent,
            };
            worn.push((path.clone(), base));
            match file {
                OverlayEntry::Content { bytes, .. } => {
                    engine.set_content(path, bytes);
                }
                // A tombstone removes the path from the agent's view; the
                // captured `WornBase` restores it after the turn. Absent
                // targets no-op (an already-absent path has nothing to
                // remove — `remove_file` answers the miss harmlessly).
                OverlayEntry::Removed { .. } => {
                    let _ = engine.remove_file(path);
                }
            }
        }
        self.worn = Some((context, worn));
        // After the engine borrow ends: the barrier's rejections (#1549)
        // join the same advisory stage as the other apply sites.
        self.note_rejections(rejections);
    }

    /// Sweeps the runtime's shared overlay store once the garbage since the
    /// last sweep crossed a watermark (daemon-audit finding 2: without a
    /// driver the store accumulates every distinct edit state for the
    /// session's life): the entry count (small documents) or the byte tally
    /// (#947 F7 — a few huge documents must not sit under the entry
    /// threshold). O(live), so idle sessions pay nothing.
    fn gc_if_due(&mut self) {
        let contents = self.runtime.stored_contents();
        if self.gc_bytes_since_sweep >= self.gc_byte_limit
            || contents.saturating_sub(self.gc_watermark) >= GC_CONTENTS_THRESHOLD
        {
            self.runtime.sweep();
            self.gc_watermark = self.runtime.stored_contents();
            self.gc_bytes_since_sweep = 0;
        }
    }

    /// The delta-cursor table's cap eviction (#947 F8): past the cap, keep
    /// the newest 7/8 by cursor and drop the rest — the rows only a client
    /// paging from a very old `since` could still ask about. An evicted
    /// path filters out of delta answers like a never-changed file; the
    /// contract sends such clients to a re-sync. O(n log n) per trigger,
    /// one trigger per cap/8 insertions — amortized O(log n) per write.
    fn evict_delta_paths(&mut self) {
        let keep = self.delta_path_cap * 7 / 8;
        if self.changed.len() <= self.delta_path_cap {
            return;
        }
        let mut by_cursor: Vec<(u64, PathBuf)> = self
            .changed
            .iter()
            .map(|(path, &cursor)| (cursor, path.clone()))
            .collect();
        by_cursor.sort_unstable();
        for (_, path) in &by_cursor[..by_cursor.len() - keep] {
            self.changed.remove(path);
        }
    }

    /// Stages one overlay mutation on the queued write task, last-wins per
    /// path: a batch's earlier ops for the same path are unobservable (ops
    /// on distinct paths commute, and the overlay declares the end state),
    /// so K batched edits of one file stage one text, not K full copies.
    fn stage(&mut self, change: OverlayChange) {
        let path = match &change {
            OverlayChange::Set { path, .. } | OverlayChange::Remove { path } => path,
        };
        self.staged.retain(|staged| match staged {
            OverlayChange::Set { path: old, .. } | OverlayChange::Remove { path: old } => {
                old != path
            }
        });
        self.staged.push(change);
    }

    /// Every daemon write is `Normal` (see the module's tier mapping): a
    /// write's tier only competes against other writes, and applying input
    /// is never the request itself — the read it enables is. The write task
    /// rides the default context's queue; its apply fans out at the drain.
    fn ensure_write(&mut self) {
        if self.write.is_none() {
            let cookie = self.next_cookie();
            // Invariant: the default context lives for the session, so the enqueue cannot reject it.
            self.runtime
                .enqueue(self.default_context, true, Tier::Normal, cookie)
                .expect("the default context lives for the session");
            self.write = Some(cookie);
        }
    }

    /// Queues the read task for `context` at `tier` when the context has
    /// none queued (the tier mapping lives in the module docs; callers pass
    /// it per intake path).
    fn ensure_read(&mut self, context: ContextId, tier: Tier) {
        if self.reads.iter().any(|pending| pending.context == context) {
            return;
        }
        let cookie = self.next_cookie();
        // Invariant: `context` is a session-lived context, so the enqueue cannot reject it.
        self.runtime
            .enqueue(context, false, tier, cookie)
            .expect("session contexts live for the session");
        self.reads.push(PendingRead {
            context,
            cookie,
            requests: Vec::new(),
            tier,
        });
    }

    /// Queues `context`'s warm task at `Tier::Background` when none is
    /// queued — the warm lane's only producer (#2739). The task carries
    /// no payload: the drain arm steps `Engine::warm_step` against the
    /// context's engine. Enqueue stamps the context's current epoch, so
    /// a write landing before the drain voids the task at the drain
    /// point — the foreground-wins semantic in the scheduler's own
    /// discipline.
    fn ensure_warm(&mut self, context: ContextId) {
        if self.warm_cookies.values().any(|&queued| queued == context) {
            return;
        }
        let cookie = self.next_cookie();
        // Invariant: `context` is a session-lived context, so the enqueue cannot reject it.
        self.runtime
            .enqueue(context, false, Tier::Background, cookie)
            .expect("session contexts live for the session");
        self.warm_cookies.insert(cookie, context);
    }

    /// The warm lane's deadline (the idle self-wake): while warm work is
    /// armed or queued, `Some` of the next tick — the main loop folds it
    /// into its idle-receive bound next to the fix budget, the snapshot
    /// debounce, and the publish retry, so a quiet session keeps
    /// stepping the lane one chunk per wake. `None` while nothing is
    /// warm-pending — the receive blocks freely.
    #[must_use]
    pub(crate) fn warm_deadline(&self) -> Option<Instant> {
        self.warm_next
    }

    /// Fires the warm tick once it is due (`now` past `warm_next`):
    /// queues a warm task for every warm-pending context and drains —
    /// the warm tasks execute behind any foreground tasks the drain
    /// also holds. Returns `None` while nothing is due, the same
    /// contract as [`Self::retry_deferred_publish`].
    #[must_use]
    pub(crate) fn service_warm_tick(&mut self, now: Instant) -> Option<Turn> {
        let deadline = self.warm_next?;
        if now < deadline {
            return None;
        }
        self.warm_next = None;
        for index in 0..self.context_ids.len() {
            let context = self.context_ids[index];
            if self.engine(context).warm_pending() {
                self.ensure_warm(context);
            }
        }
        // Nothing armed and nothing queued: the deadline was stale (the
        // last step disarmed the lane) — skip the empty drain.
        if self.warm_cookies.is_empty() {
            return None;
        }
        Some(self.service())
    }

    fn next_cookie(&mut self) -> u64 {
        self.next_cookie += 1;
        self.next_cookie
    }

    /// A session context's engine: analyze, queries, content reads.
    fn engine(&self, context: ContextId) -> &Engine {
        // Invariant: session contexts are opened at assembly and never closed.
        self.runtime
            .context_state(context)
            .expect("session contexts live for the session")
    }

    fn engine_mut(&mut self, context: ContextId) -> &mut Engine {
        // Invariant: session contexts are opened at assembly and never closed.
        self.runtime
            .context_state_mut(context)
            .expect("session contexts live for the session")
    }

    /// Runs the engine barrier + recompute on one context: `analyze(&[])`
    /// applies the overlay and returns the merged diagnostic set of every
    /// live library, canonically sorted. The apply's `SourceRejected`
    /// events (the sweep's discovery sets, anything else still pending)
    /// feed the rejection advisories (#1549). The run rides the session's
    /// quit token (#2729): a serve-loop signal flipping the bound cell
    /// stops the recompute inside the checkpoint stride, so the turn —
    /// and the shutdown ladder behind it — is no longer hostage to a
    /// slow analysis.
    ///
    /// `targets` is the engine's file-aim set (#4234): non-empty runs the
    /// targeted turn — only the libraries owning those files
    /// recompute/replay, and the returned set is exactly their rows — so
    /// the serve-early face (#4268) answers one file's libraries while
    /// every other dirty library waits for the settle. An empty set is the
    /// full turn and, when it completes, settles the context: the rows of
    /// every live library are current from here until content or the
    /// universe next moves.
    fn analyze_with_targets(
        &mut self,
        context: ContextId,
        targets: &[FileId],
    ) -> Result<Vec<Diagnostic>, Cancelled> {
        let mut rejections = Vec::new();
        // A clone against the disjoint-field rule: the engine borrow is
        // `&mut self`, so the token travels by `Arc` — one refcount bump
        // per analysis, nothing on the checkpoint path.
        let quit = self.quit.clone();
        let analyzed = self.engine_mut(context).analyze(
            targets,
            &mut rejection_collector(&mut rejections),
            &quit,
        );
        self.note_rejections(rejections);
        let rows = analyzed?;
        if targets.is_empty() {
            self.settled.insert(context);
        }
        Ok(rows)
    }

    /// The untargeted full-turn alias the tests drive directly; production
    /// callers go through [`Self::analyze_with_lints`].
    #[cfg(test)]
    fn analyze(&mut self, context: ContextId) -> Result<Vec<Diagnostic>, Cancelled> {
        self.analyze_with_targets(context, &[])
    }

    /// The one-shot plugin crash row's exact marker: the crash CODE under the
    /// engine's own `source` tag (the convert pass stamps every engine row
    /// `dartq`). Code alone is not exact — plugin codes are free-form, so a
    /// plugin emitting the crash code under its own source must keep its rows
    /// in the retained baseline.
    fn is_engine_crash_row(row: &wire::Diagnostic) -> bool {
        row.code == dartq_diagnostics::DARTQ_PLUGIN_CRASHED.name && row.source == "dartq"
    }

    /// Diffs the fresh row set against the published baseline and returns
    /// one [`Publish`] per pushed file: a push goes out when a file's
    /// diagnostic set differs from what was last published for it — the
    /// changed set plus every baseline file whose diagnostics vanished
    /// entirely (the clearing push; a push replaces the client's set, so
    /// the empty array retracts it). The pushed set and the recorded
    /// baseline are the same rows (the one-shot plugin crash rows are a
    /// concern of the plugin merge step, which baselines its findings but
    /// not its crash rows). Order is by URI, so the push sequence is
    /// deterministic.
    fn plan_publishes(&mut self, rows: Vec<(FileId, wire::Diagnostic)>) -> Vec<Publish> {
        let mut current: FxHashMap<dartq_diagnostics::FileId, Vec<wire::Diagnostic>> =
            FxHashMap::default();
        for (file, diagnostic) in rows {
            current.entry(file).or_default().push(diagnostic);
        }
        // Reconsider every diagnosed file and every baseline file whose
        // diagnostics vanished entirely.
        let mut files: Vec<dartq_diagnostics::FileId> = current.keys().copied().collect();
        files.extend(
            self.published
                .iter()
                .filter(|(file, previous)| !previous.is_empty() && !current.contains_key(*file))
                .map(|(file, _)| *file),
        );
        // Plus every path an applied write touched: a never-published file
        // whose fresh rows are empty falls outside both inputs above, and
        // its one push — the applied write's client-visible anchor — must
        // still go out (the empty set then becomes its baseline). Resolved
        // against the live table; a path the engine never interned has no
        // rows to publish. The set drains here: a contained turn kept it
        // pending for exactly this plan.
        let forced = std::mem::take(&mut self.publish_force);
        files.extend(forced.into_iter().filter_map(|path| {
            self.engine(self.default_context)
                .file_table()
                .try_file_id(&path)
        }));
        files.sort_unstable();
        files.dedup();

        let mut publishes: Vec<Publish> = Vec::new();
        for file in files {
            let now = match current.entry(file) {
                Entry::Occupied(occupied) => occupied.remove(),
                Entry::Vacant(_) => Vec::new(),
            };
            if self
                .published
                .get(&file)
                .is_some_and(|before| *before == now)
            {
                continue;
            }
            let Some(path) = self
                .engine(self.default_context)
                .file_table()
                .path(file)
                .map(std::path::Path::to_path_buf)
            else {
                continue;
            };
            self.published.insert(file, now.clone());
            publishes.push(Publish {
                uri: uri::from_path(&path),
                diagnostics: now,
            });
        }
        publishes.sort_by(|a, b| a.uri.cmp(&b.uri));
        publishes
    }

    /// Converts one engine diagnostic to the wire shape — the wire-shape
    /// module's conversion (`crate::wire::convert`), borrowed from the
    /// analyzed context's resident state. Returns `None` only for a
    /// non-resident file, which the engine's "live libraries only"
    /// contract excludes.
    fn convert(&self, context: ContextId, diagnostic: &Diagnostic) -> Option<wire::Diagnostic> {
        #[cfg(test)]
        crate::probe::count_conversion();
        crate::wire::convert(self.engine(context), diagnostic)
    }
}

/// Confines an RPC-supplied write path to the workspace root (#947 F4):
/// relative paths join the root, then the root prefix is stripped
/// component-wise and the remainder resolved lexically — any path outside
/// the root (an absolute path elsewhere, or enough `..` to climb out) is
/// rejected. The overlay stores the returned normalized absolute path, so
/// the commit-side check ([`ensure_canonical_child`]) never sees a `..`
/// component.
fn confine_to_workspace(root: &Path, path: &Path) -> Result<PathBuf, SessionError> {
    let escape = || {
        SessionError::InvalidParams(format!(
            "overlay path escapes the workspace root: {}",
            path.display()
        ))
    };
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    // Component-wise prefix strip, so a sibling directory can never pass by
    // sharing a textual prefix with the root.
    let Ok(rest) = joined.strip_prefix(root) else {
        return Err(escape());
    };
    // Resolve the remainder lexically; a `..` at its floor is the escape.
    let mut stack: Vec<Component<'_>> = Vec::new();
    for component in rest.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(escape());
                }
            }
            component => stack.push(component),
        }
    }
    let mut confined = root.to_path_buf();
    for component in stack {
        confined.push(component.as_os_str());
    }
    Ok(confined)
}

/// The commit-time half of the write confinement (#947 F4, belt and
/// braces): staging validated the path lexically, but a symlink planted in
/// the worktree between staging and commit could aim the write outside.
/// Canonicalizes the deepest existing ancestor of `path` (following
/// symlinks), re-joins the not-yet-existing tail (staged paths carry no
/// `..`, so the tail cannot re-enter an escape), and requires the result to
/// stay under the already-canonicalized `canonical_root`.
fn ensure_canonical_child(canonical_root: &Path, path: &Path) -> Result<(), SessionError> {
    let mut ancestor = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let canonical = loop {
        match fs::canonicalize(&ancestor) {
            Ok(canonical) => break canonical,
            Err(error) => {
                let Some(name) = ancestor.file_name() else {
                    return Err(SessionError::Io(error));
                };
                tail.push(name.to_os_string());
                if !ancestor.pop() {
                    return Err(SessionError::Io(error));
                }
            }
        }
    };
    let mut full = canonical;
    for name in tail.into_iter().rev() {
        full.push(name);
    }
    if full.starts_with(canonical_root) {
        Ok(())
    } else {
        Err(SessionError::InvalidParams(format!(
            "overlay path escapes the workspace root: {}",
            path.display()
        )))
    }
}

/// The committed buffer's disk write (#962 P3-3): the leaf open carries
/// `O_NOFOLLOW` where the platform defines it. The canonical confinement
/// check and this open are separate filesystem operations, and a plain
/// open follows a symlink swapped onto the final component between them —
/// the buffer would land wherever it aims, inside or outside the root.
/// `O_NOFOLLOW` moves the rejection into the open itself, closing the
/// race the best userspace re-check could only narrow. Parent components
/// stay under the confinement walk: a mid-path swap inside the remaining
/// microsecond window is out of model for the local single-operator trust
/// domain (eliminating it needs per-component `openat`, beyond std).
#[cfg(unix)]
fn write_committed(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(LEAF_OPEN_FLAGS)
        .open(path)?
        .write_all(bytes)
}

/// The non-unix fallback: a plain create-truncate write (the confinement
/// check remains the gate).
#[cfg(not(unix))]
fn write_committed(path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::write(path, bytes)
}

/// The leaf-open flags for [`write_committed`]: `O_NOFOLLOW` where this
/// exact value is the platform's (xnu `sys/fcntl.h`; the Linux uapi
/// `asm-generic/fcntl.h` generic bits), zero — no extra flags — elsewhere.
/// mips/sparc/alpha Linux define different values and get zero rather
/// than a wrong bit.
#[cfg(target_os = "macos")]
const LEAF_OPEN_FLAGS: i32 = 0o100;
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )
))]
const LEAF_OPEN_FLAGS: i32 = 0o400000;
#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )
    )
)))]
const LEAF_OPEN_FLAGS: i32 = 0;

#[cfg(test)]
mod tests {
    use super::*;

    /// N applies inside the debounce window collapse into one save trigger;
    /// a second check after the flush does not re-trigger.
    #[test]
    fn debounce_collapses_applies_into_one_flush() {
        let mut sink = SnapshotSink {
            store: None,
            dirty: false,
            last_apply: None,
        };
        let applied = Instant::now();

        // Three applies across three turns, all inside the window; pin the
        // last apply to the test's base instant so the window math is exact
        // (note_apply stamps the real clock).
        sink.note_apply();
        sink.note_apply();
        sink.note_apply();
        sink.last_apply = Some(applied);
        assert!(sink.dirty);
        assert!(
            !sink.flush_if_due(applied + Duration::from_millis(499)),
            "inside the window nothing saves"
        );
        assert!(sink.dirty, "an unflushed sink stays dirty");

        // Past the window: exactly one save trigger, and the sink is clean.
        assert!(sink.flush_if_due(applied + SNAPSHOT_DEBOUNCE));
        assert!(!sink.dirty);
        assert!(
            !sink.flush_if_due(applied + Duration::from_secs(1)),
            "a clean sink never re-triggers"
        );
    }

    /// The end-of-session flush saves a dirty sink regardless of the window.
    #[test]
    fn flush_saves_dirty_sink_regardless_of_age() {
        let mut sink = SnapshotSink {
            store: None,
            dirty: false,
            last_apply: None,
        };
        sink.note_apply();
        // A fresh apply (0 ms old) still flushes at session end.
        sink.flush();
        assert!(!sink.dirty);
    }

    /// The deadline is the single source of truth for the window: clean
    /// sinks never bound the main loop's receive, dirty sinks do until the
    /// flush lands (#347: an idle daemon saves at the deadline instead of
    /// blocking forever with a pending save).
    #[test]
    fn flush_deadline_tracks_the_dirty_window() {
        let mut sink = SnapshotSink {
            store: None,
            dirty: false,
            last_apply: None,
        };
        assert!(
            sink.deadline().is_none(),
            "a clean sink never bounds the receive"
        );

        let applied = Instant::now();
        sink.note_apply();
        let deadline = sink.deadline().expect("a dirty sink bounds the receive");
        assert!(deadline > applied, "the deadline lies past the apply");
        assert!(
            deadline <= applied + SNAPSHOT_DEBOUNCE + Duration::from_millis(50),
            "the deadline is the apply instant plus the window"
        );

        sink.flush();
        assert!(
            sink.deadline().is_none(),
            "flushed: the receive blocks freely again"
        );
    }

    use crate::commands::Request;
    use crate::test_fixtures::{BROKEN_MAIN, CLEAN_MAIN, Workspace, store_root};
    use dartq_commands::Verbosity;
    use dartq_commands::workspace::StaleConfigAdvisory;
    use dartq_pub::StaleReason;
    use dartq_snapshot::DEFAULT_CAPACITY_BYTES;

    /// A session over a throwaway workspace with a throwaway snapshot root.
    fn fixture(name: &str) -> (Workspace, Session) {
        fixture_with(name, BROKEN_MAIN)
    }

    /// [`fixture`] over custom on-disk `lib/main.dart` content.
    fn fixture_with(name: &str, main_dart: &str) -> (Workspace, Session) {
        let workspace = Workspace::new(main_dart);
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root(name)),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let session = Session::with_store(workspace.engine_config(), store, None).expect("session");
        (workspace, session)
    }

    /// The in-memory half of [`Session::queue_disk_changes`]: stages one
    /// whole-file set and queues the write + publish read the intake would.
    /// Tests use it for synthetic payloads that should not touch the disk
    /// (oversized or mid-batch bytes); disk-truth tests go through
    /// `fs::write` + `queue_disk_changes` instead.
    fn sync_text(session: &mut Session, path: &Path, text: &str) {
        session.stage(OverlayChange::Set {
            path: path.to_path_buf(),
            bytes: text.as_bytes().to_vec(),
        });
        session.ensure_write();
        session.ensure_read(session.default_context, Tier::Normal);
    }

    /// The stale-config advisory (#741): a session assembled with the
    /// advisory leads its first drain with exactly one publish anchored at
    /// the config path — INFO severity, the dartq/* code, the assembly's
    /// message — and
    /// no later drain repeats it; an assembly without the advisory never
    /// publishes the config URI.
    #[test]
    fn stale_config_advisory_publishes_once_at_session_start() {
        let workspace = Workspace::new(BROKEN_MAIN);
        let config_path = workspace.path(".dart_tool/package_config.json");
        let advisory = WorkspaceAdvisory::Stale(StaleConfigAdvisory {
            reasons: vec![StaleReason::MissingLockFile],
            config_path: config_path.clone(),
        });
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("stale-advisory-stale")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session =
            Session::with_store(workspace.engine_config(), store, Some(advisory)).expect("session");

        session.sweep().expect("sweep");
        let turn = session.service();
        let config_uri = uri::from_path(&config_path);
        let pushes: Vec<_> = turn
            .publishes
            .iter()
            .filter(|push| push.uri == config_uri)
            .collect();
        assert_eq!(pushes.len(), 1, "exactly one advisory push");
        assert_eq!(
            turn.publishes[0].uri, config_uri,
            "the advisory leads the turn's publishes"
        );
        let push = pushes[0];
        assert_eq!(push.diagnostics.len(), 1, "one advisory row");
        let row = &push.diagnostics[0];
        assert_eq!(row.severity, 3, "INFO — the registry row's severity");
        assert_eq!(row.code, "dartq/package_config_out_of_date");
        assert_eq!(row.source, "dartq");
        assert_eq!(row.range.start.line, 0, "the row names a file, not a span");
        assert!(
            row.message.contains("pubspec.lock is missing"),
            "the message carries the assembly's reasons: {}",
            row.message
        );

        // The push is exactly-once: a later drain (a fresh analyze turn)
        // never carries the config URI again.
        session.queue_command(
            RequestId::Num(1),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.iter().all(|push| push.uri != config_uri),
            "the advisory never republishes"
        );

        // The fresh face: without the advisory, no config-URI push ever.
        let fresh = Workspace::new(BROKEN_MAIN);
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("stale-advisory-fresh")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session = Session::with_store(fresh.engine_config(), store, None).expect("session");
        session.sweep().expect("sweep");
        let turn = session.service();
        let fresh_uri = uri::from_path(&fresh.path(".dart_tool/package_config.json"));
        assert!(
            turn.publishes.iter().all(|push| push.uri != fresh_uri),
            "a fresh assembly never publishes the advisory"
        );
    }

    /// The serve face's `dartq.yaml` advisory (#4106): a mid-session
    /// project-tier edit surfaces exactly one restart advisory naming the
    /// project slot — the drain's own tick consumes the change (a later
    /// tick stays silent), an unchanged file never re-advises, and neither
    /// a `.dart` nor a pubspec edit advises at all (their moves are the
    /// stamps'/intake's business, never the governing config's). The arm
    /// passes no home, mirroring the watch tests' posture — no global
    /// slot, so the project tier is the only one that can fire.
    #[test]
    fn serve_advises_once_on_a_mid_session_config_edit() {
        let (workspace, mut session) = fixture("serve-config-advisory");
        let project = workspace.root.join(dartq_commands::config::FILE_NAME);
        fs::write(&project, "version: 1\n").expect("seed the project config");
        session.arm_config_advisory(None);

        // A differing length moves the fingerprint even under an mtime tie.
        fs::write(&project, "version: 1\ncache:\n  size_limit_gib: 4\n").expect("edit");
        // The drain the advisory hangs on: its tick advises, and the very
        // next tick — the drain's own cadence — reads the settled state.
        session.refresh_workspace_state();
        assert!(
            session.advise_config_change().is_empty(),
            "the drain consumed the change: never two advisories for one edit"
        );

        // A second edit advises in its turn, exactly once, naming the
        // project slot; an immediate re-tick stays silent.
        fs::write(&project, "version: 1\ncache:\n  size_limit_gib: 8\n").expect("edit again");
        assert_eq!(
            session.advise_config_change(),
            vec![project.clone()],
            "one advisory naming the project slot"
        );
        assert!(
            session.advise_config_change().is_empty(),
            "the settled change never re-advises"
        );

        // A `.dart` edit and a pubspec edit never advise: neither moves a
        // governing slot.
        fs::write(workspace.path("lib/main.dart"), "var edited = 2;\n").expect("dart edit");
        let pubspec = workspace.path("pubspec.yaml");
        let moved_pubspec = format!(
            "{}# advisory probe\n",
            fs::read_to_string(&pubspec).expect("read the pubspec"),
        );
        fs::write(&pubspec, moved_pubspec).expect("pubspec edit");
        assert!(
            session.advise_config_change().is_empty(),
            "content and context inputs never advise"
        );

        fs::remove_dir_all(&workspace.root).ok();
    }

    /// The universe rebuild (#2675): a mid-session package-config rewrite
    /// re-derives the analysis universe before the next answer — the same
    /// session that answered the dangling `package:dep/extra.dart` import
    /// as an error answers clean once the config names the dependency,
    /// and the routed answer's `packages` stamp names the config bytes
    /// the fresh universe was assembled from (the caller's
    /// belt-and-braces input).
    #[test]
    fn a_moved_package_config_rebuilds_the_universe_before_the_next_answer() {
        let (workspace, mut session) = fixture_with(
            "universe-rebuild",
            "import 'package:dep/extra.dart';\n\nint main() => extra();\n",
        );
        session.sweep().expect("sweep");
        let _ = session.service();
        let pull = |session: &mut Session, id: i64| {
            session.queue_command(
                RequestId::Num(id),
                Request::Analyze {
                    targets: Vec::new(),
                    format: Some(crate::commands::RenderFormat::Lon),
                    verbosity: Verbosity::Compact,
                    agent: None,
                    context: None,
                    serve_early: false,
                },
            );
            let turn = session.service();
            turn.answers[0]
                .1
                .as_ref()
                .expect("the routed pull answers")
                .as_value()
                .into_owned()
        };

        // Before: the resolution does not know `dep` — the import dangles.
        let before = pull(&mut session, 1);
        assert!(
            before["stdout"]
                .as_str()
                .expect("the routed face renders stdout")
                .contains("uri_does_not_exist"),
            "the dangling import is an error before the dependency exists: {before}"
        );

        // The dependency joins the resolution (a pub get's shape: the
        // config names it, the package lands beside the workspace).
        let dep = workspace
            .root
            .parent()
            .expect("the temp parent")
            .join("dartq-daemon-test-dep-universe-rebuild");
        std::fs::create_dir_all(dep.join("lib")).expect("the dep lib dir");
        std::fs::write(
            dep.join("pubspec.yaml"),
            "name: dep\nenvironment:\n  sdk: ^3.5.0\n",
        )
        .expect("the dep pubspec");
        std::fs::write(dep.join("lib/extra.dart"), "int extra() => 1;\n").expect("the dep lib");
        let config_path = workspace.path(".dart_tool/package_config.json");
        std::fs::write(
            &config_path,
            concat!(
                r#"{"configVersion": 2, "packages": ["#,
                r#"{"name": "fixture", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"}, "#,
                r#"{"name": "dep", "rootUri": "../../dartq-daemon-test-dep-universe-rebuild", "packageUri": "lib/", "languageVersion": "3.5"}"#,
                r#"], "generator": "pub", "generatorVersion": "3.13.1"}"#,
            ),
        )
        .expect("the fresh config");

        // After: the same session's next answer reflects the new universe —
        // clean, with the stamp naming the config bytes on disk now.
        let after = pull(&mut session, 2);
        let stdout = after["stdout"]
            .as_str()
            .expect("the routed face renders stdout");
        assert!(
            !stdout.contains("uri_does_not_exist") && !stdout.contains("undefined_function"),
            "the once-dangling import now resolves (no stale universe): {after}"
        );
        assert!(
            stdout.contains("diags:[]"),
            "the tree answers clean: {after}"
        );
        let packages = after.get("packages").expect("the stamp rides the answer");
        assert_eq!(
            packages["path"].as_str().expect("the config path"),
            config_path.display().to_string()
        );
        let meta = std::fs::metadata(&config_path).expect("the config stats");
        assert_eq!(
            packages["size"].as_u64(),
            Some(meta.len()),
            "the stamp names the config's current bytes: {packages}"
        );
        let _ = std::fs::remove_dir_all(&dep);
    }

    /// The span-capacity rejection advisories (#1549): an oversized staged
    /// write pushes exactly one INFO row at the file's URI — the pinned
    /// `dartq/*` code and the CLI analyze face's rejection clause — the
    /// same bytes re-synced re-fire the engine event but stage no second
    /// push (the rejection map is the throttle), and a healed write
    /// retracts with the empty set (diagnostics replace per URI).
    ///
    /// The oversized content is staged directly ([`Session::stage`]) rather
    /// than through `queue_disk_changes`: the sync's `fs::read` would fault
    /// every page of a real oversized file into RSS, while the staged
    /// `vec![0; …]` stays untouched (lazily mapped zero pages) — the
    /// overlay gate reads only the length, so the pin exercises the same
    /// event path without the memory.
    #[test]
    fn source_rejection_pushes_once_dedupes_and_retracts() {
        let (workspace, mut session) = fixture_with("source-rejection-advisory", CLEAN_MAIN);
        session.sweep().expect("sweep");
        let _ = session.service();

        let big = workspace.path("lib/big.dart");
        let uri = uri::from_path(&big);
        session.stage(OverlayChange::Set {
            path: big.clone(),
            bytes: vec![0u8; MAX_SOURCE_BYTES + 1],
        });
        let turn = session.service();
        let push = turn
            .publishes
            .iter()
            .find(|push| push.uri == uri)
            .expect("the rejection advisory pushes this turn");
        assert_eq!(push.diagnostics.len(), 1, "one advisory row");
        let row = &push.diagnostics[0];
        assert_eq!(row.severity, 3, "INFO — the advisory row's severity");
        assert_eq!(row.code, DARTQ_SOURCE_REJECTED.name);
        assert_eq!(row.source, "dartq");
        assert_eq!(row.range.start.line, 0, "the row names a file, not a span");
        assert_eq!(
            row.message,
            format!(
                "source exceeds the {MAX_SOURCE_BYTES}-byte analysis capacity; \
                 the file is excluded from analysis"
            )
        );

        // The re-synced oversized bytes re-fire the event in every
        // context's gate; the dedupe map stages no second push.
        session.stage(OverlayChange::Set {
            path: big.clone(),
            bytes: vec![0u8; MAX_SOURCE_BYTES + 1],
        });
        let turn = session.service();
        assert!(
            turn.publishes.iter().all(|push| push.uri != uri),
            "the same rejection never republishes: {:?}",
            turn.publishes
        );

        // A healed write lands under the capacity: the empty set clears
        // the advisory row at the client.
        session.stage(OverlayChange::Set {
            path: big,
            bytes: b"void main() {}\n".to_vec(),
        });
        let turn = session.service();
        let push = turn
            .publishes
            .iter()
            .find(|push| push.uri == uri)
            .expect("the heal retracts the advisory");
        assert!(
            push.diagnostics.is_empty(),
            "the empty set is the clear: {:?}",
            push.diagnostics
        );
    }

    /// The pull face after #2657: `dartq/analyze` answers the CLI's own
    /// document (the shared `diags_document` builder — `root` key, located
    /// files, the CLI's row order), and the stale-config advisory rides
    /// its push channel alone, never the machine pull — the CLI prints the
    /// advisory on its human stream, and the machine faces now match it
    /// byte for byte. The push stays exactly-once across the same turns;
    /// the advisory never appears as a pull row, stale or fresh.
    #[test]
    fn analyze_pull_is_the_cli_document_and_keeps_the_advisory_off() {
        let workspace = Workspace::new(BROKEN_MAIN);
        let config_path = workspace.path(".dart_tool/package_config.json");
        let config_uri = uri::from_path(&config_path);
        let advisory = WorkspaceAdvisory::Stale(StaleConfigAdvisory {
            reasons: vec![StaleReason::MissingLockFile],
            config_path: config_path.clone(),
        });
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("stale-advisory-pull")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session =
            Session::with_store(workspace.engine_config(), store, Some(advisory)).expect("session");

        session.sweep().expect("sweep");
        let start = session.service();
        assert!(
            start.publishes.iter().any(|push| push.uri == config_uri),
            "the session-start push carries the advisory"
        );

        // First pull: the CLI document — the workspace root rides once,
        // the rows locate against it, and no advisory row rides the
        // machine face.
        session.queue_command(
            RequestId::Num(1),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let answer = turn.answers[0]
            .1
            .as_ref()
            .expect("the pull answers")
            .as_value();
        assert_eq!(
            answer["root"],
            workspace.root.display().to_string(),
            "the CLI document's root key: {answer}"
        );
        let rows = answer["diags"].as_array().expect("diagnostics rows");
        assert!(!rows.is_empty(), "the pull is not empty");
        assert_eq!(rows[0]["file"], "lib/main.dart", "the located spelling");
        assert!(
            rows.iter().all(|row| row["file"] != config_uri.as_str()
                && row["code"] != "dartq/package_config_out_of_date"),
            "the advisory never rides the machine pull: {answer}"
        );
        assert!(
            !turn.publishes.iter().any(|push| push.uri == config_uri),
            "the push stays exactly-once across pulls"
        );

        // A source-only edit turn: the verdict cannot change, and the pull
        // still carries no config row while the push never repeats.
        let main = workspace.path("lib/main.dart");
        std::fs::write(&main, CLEAN_MAIN).expect("rewrite on disk");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let answer = turn.answers[0]
            .1
            .as_ref()
            .expect("the post-edit pull answers")
            .as_value();
        let rows = answer["diags"].as_array().expect("diagnostics rows");
        assert!(
            rows.iter().all(|row| row["file"] != config_uri.as_str()),
            "the advisory stays off the pull after a source-only edit: {answer}"
        );
        assert!(
            !turn.publishes.iter().any(|push| push.uri == config_uri),
            "the push never republishes after an edit"
        );

        // The fresh face: without the advisory, no pull ever carries the
        // config row.
        let fresh = Workspace::new(BROKEN_MAIN);
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("stale-advisory-pull-fresh")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session = Session::with_store(fresh.engine_config(), store, None).expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let fresh_uri = uri::from_path(&fresh.path(".dart_tool/package_config.json"));
        let fresh_answer = turn.answers[0]
            .1
            .as_ref()
            .expect("the fresh pull answers")
            .as_value();
        let rows = fresh_answer["diags"].as_array().expect("diagnostics rows");
        assert!(
            rows.iter().all(|row| row["file"] != fresh_uri.as_str()),
            "a fresh assembly's pull never carries the advisory"
        );
    }

    /// The config-input watch sweep's advisory heal: a re-evaluation over a
    /// resolution that went stale behind the session re-arms the verdict
    /// (the fresh row republishes exactly once, riding the push channel
    /// alone), a re-evaluation over a healed resolution clears it (the
    /// retraction is one empty set at the previous anchor), and a
    /// re-evaluation over an unchanged resolution stages nothing — the
    /// once-per-session push economics hold. Source edits never reach the
    /// re-evaluation (only the watched config inputs route to it), and the
    /// pull face never carries the advisory in any state (#2657).
    #[test]
    fn config_input_sweep_heals_the_workspace_advisory() {
        let workspace = Workspace::new(BROKEN_MAIN);
        let config_path = workspace.path(".dart_tool/package_config.json");
        let config_uri = uri::from_path(&config_path);
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("advisory-heal")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session =
            Session::with_store(workspace.engine_config(), store, None).expect("session");
        session.sweep().expect("sweep");
        // The session-start push fired with no advisory: the fixture's
        // resolution is fresh.
        let turn = session.service();
        assert!(
            turn.publishes.iter().all(|push| push.uri != config_uri),
            "the fresh assembly starts advisory-free"
        );

        // The resolution goes stale behind the session (the on-disk config
        // no longer matches the running SDK).
        std::fs::write(
            &config_path,
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.9.0"}"#,
        )
        .expect("stale config");
        session.refresh_workspace_advisory();
        session.queue_command(
            RequestId::Num(1),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let pushes: Vec<_> = turn
            .publishes
            .iter()
            .filter(|push| push.uri == config_uri)
            .collect();
        assert_eq!(pushes.len(), 1, "the re-armed advisory publishes once");
        assert_eq!(pushes[0].diagnostics.len(), 1, "one advisory row");
        assert_eq!(
            pushes[0].diagnostics[0].code,
            "dartq/package_config_out_of_date"
        );
        assert!(
            pushes[0].diagnostics[0]
                .message
                .contains("generated by Dart 3.9.0"),
            "the pushed row names the fresh verdict: {:?}",
            pushes[0].diagnostics[0].message
        );
        let pull_answer = turn.answers[0]
            .1
            .as_ref()
            .expect("the pull answers")
            .as_value();
        let rows = pull_answer["diags"].as_array().expect("diagnostics rows");
        assert!(
            rows.iter().all(|row| row["file"] != config_uri.as_str()),
            "the healed verdict rides the push, never the machine pull: {rows:?}"
        );

        // The heal: the resolution catches up (`dart pub get` rewrote the
        // config). The cleared verdict retracts once as an empty set at the
        // previous anchor, and the pull stops carrying the row.
        std::fs::write(
            &config_path,
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.13.1"}"#,
        )
        .expect("healed config");
        session.refresh_workspace_advisory();
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let pushes: Vec<_> = turn
            .publishes
            .iter()
            .filter(|push| push.uri == config_uri)
            .collect();
        assert_eq!(pushes.len(), 1, "the cleared advisory retracts once");
        assert!(
            pushes[0].diagnostics.is_empty(),
            "the retraction is an empty set"
        );
        let healed_answer = turn.answers[0]
            .1
            .as_ref()
            .expect("the healed pull answers")
            .as_value();
        let rows = healed_answer["diags"].as_array().expect("diagnostics rows");
        assert!(
            rows.iter().all(|row| row["file"] != config_uri.as_str()),
            "the cleared verdict no longer leads the pull"
        );

        // A re-evaluation over an unchanged resolution stages nothing.
        session.refresh_workspace_advisory();
        let turn = session.service();
        assert!(
            turn.publishes.iter().all(|push| push.uri != config_uri),
            "an unchanged verdict never republishes"
        );
    }

    /// The advisory state machine degrades instead of panicking under
    /// watch-event interleavings (#1834): duplicate
    /// `refresh_workspace_advisory` calls in the pushed state — an unchanged
    /// standing verdict, and the both-verdicts-clear neighborhood the
    /// degrade arm covers — never panic and never stage a republish; the
    /// pull stays the advisory-free CLI document and the retract stays
    /// exactly-once.
    #[test]
    fn stale_advisory_refresh_degrades_without_unreachable() {
        let workspace = Workspace::new(BROKEN_MAIN);
        let config_path = workspace.path(".dart_tool/package_config.json");
        let config_uri = uri::from_path(&config_path);
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("advisory-degrade")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session =
            Session::with_store(workspace.engine_config(), store, None).expect("session");
        session.sweep().expect("sweep");
        // The session-start push fired with no advisory: the fixture's
        // resolution is fresh, and `advisory_pushed` stands.
        let turn = session.service();
        assert!(
            turn.publishes.iter().all(|push| push.uri != config_uri),
            "the fresh assembly starts advisory-free"
        );

        // The resolution goes stale behind the session; the re-armed
        // verdict publishes once (the standing push face).
        std::fs::write(
            &config_path,
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.9.0"}"#,
        )
        .expect("stale config");
        session.refresh_workspace_advisory();
        let turn = session.service();
        assert_eq!(
            turn.publishes
                .iter()
                .filter(|push| push.uri == config_uri)
                .count(),
            1,
            "the re-armed advisory publishes once"
        );

        // Watch-event interleaving shape: repeated refreshes over the
        // unchanged standing verdict in the pushed state stage nothing, and
        // the machine pull never carries the row (#2657 — the push face
        // owns the advisory alone).
        session.refresh_workspace_advisory();
        session.refresh_workspace_advisory();
        session.queue_command(
            RequestId::Num(1),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.iter().all(|push| push.uri != config_uri),
            "an unchanged verdict never republishes, however often the event re-fires"
        );
        let pull_answer = turn.answers[0]
            .1
            .as_ref()
            .expect("the pull answers")
            .as_value();
        let rows = pull_answer["diags"].as_array().expect("diagnostics rows");
        assert!(
            rows.iter().all(|row| row["file"] != config_uri.as_str()),
            "the pull stays the CLI document, advisory-free: {rows:?}"
        );

        // The heal retracts exactly once; further refreshes over the
        // both-verdicts-clear state — the degrade arm's neighborhood —
        // neither panic nor republish.
        std::fs::write(
            &config_path,
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.13.1"}"#,
        )
        .expect("healed config");
        session.refresh_workspace_advisory();
        let turn = session.service();
        let pushes: Vec<_> = turn
            .publishes
            .iter()
            .filter(|push| push.uri == config_uri)
            .collect();
        assert_eq!(pushes.len(), 1, "the cleared advisory retracts once");
        assert!(
            pushes[0].diagnostics.is_empty(),
            "the retraction is an empty set"
        );
        session.refresh_workspace_advisory();
        session.refresh_workspace_advisory();
        let turn = session.service();
        assert!(
            turn.publishes.iter().all(|push| push.uri != config_uri),
            "the clear-on-clear state stages nothing"
        );
    }

    /// Writer priority, deterministically: two `dartq/analyze`
    /// requests bracketing an overlay edit drain in one turn, and the
    /// request enqueued BEFORE the edit still answers with the post-write
    /// view — every write executes before any read.
    #[test]
    fn writer_priority_drains_writes_before_reads() {
        let (workspace, mut session) = fixture("writer-priority-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the sweep publishes the seeded error"
        );

        // One batch: analyze, edit, analyze — one drain serves all three.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        fs::write(&main, CLEAN_MAIN).expect("rewrite on disk");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();

        assert_eq!(turn.publishes.len(), 1, "the write's clear push");
        assert_eq!(turn.publishes[0].diagnostics, [] as [wire::Diagnostic; 0]);
        assert_eq!(
            turn.answers.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            [&RequestId::Num(2), &RequestId::Num(3)]
        );
        for (_, answer) in &turn.answers {
            let view = answer.as_ref().expect("both requests answer").as_value();
            let entries = view["diags"].as_array().expect("diagnostics array");
            assert!(entries.is_empty(), "post-write view: {entries:?}");
        }
    }

    /// The read-parallel drain (#487): a batch of coalesced requests
    /// answers in queue order regardless of the worker fan-out, every
    /// worker sees the same analyzed view (equal rows), and the full-tier
    /// request — the short-id table's only writer — still shortens in its
    /// queued position (the serial partition), preamble attached.
    #[test]
    fn coalesced_requests_answer_in_order_across_the_fan_out() {
        // The broken file lives at a long located path: the short-id
        // economics must pay (rows long enough to beat the preamble cost —
        // the located spellings the #2657 document carries are far shorter
        // than the retired URI spellings).
        let (workspace, mut session) = fixture_with("fanout-order-unit", CLEAN_MAIN);
        let long = workspace.path("lib/src/a_suitably_long_directory_name/compile_unit.dart");
        std::fs::create_dir_all(long.parent().expect("parent")).expect("dir");
        std::fs::write(&long, SYNTAX_BROKEN).expect("write the broken unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        // Seven coalesced requests in one turn: the editor-poll mix
        // (compact) around one full-tier analyze (the id-assigning writer;
        // the view's two same-path rows make the preamble pay).
        for id in 2..=7 {
            session.queue_command(
                RequestId::Num(id),
                Request::Analyze {
                    targets: Vec::new(),
                    format: None,
                    verbosity: Verbosity::Compact,
                    agent: None,
                    context: None,
                    serve_early: false,
                },
            );
        }
        session.queue_command(
            RequestId::Num(8),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Full,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();

        assert_eq!(
            turn.answers
                .iter()
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>(),
            (2..=8).map(RequestId::Num).collect::<Vec<_>>(),
            "queue order, fan-out or not: {:?}",
            turn.answers.iter().map(|(id, _)| id).collect::<Vec<_>>()
        );
        for (id, answer) in &turn.answers {
            let value = answer
                .as_ref()
                .unwrap_or_else(|error| panic!("request {id:?} answers: {error:?}"))
                .as_value();
            let rows = value["diags"].as_array().expect("rows");
            assert_eq!(rows.len(), 2, "request {id:?} sees the same view");
        }
        // The full-tier answer shortened: rows carry `s1` and the preamble
        // names the path; the compact answers stay unshortened.
        let full = turn
            .answers
            .last()
            .expect("the full answer")
            .1
            .as_ref()
            .expect("ok")
            .as_value();
        assert_eq!(full["diags"][0]["file"], "s1", "shortened");
        assert!(
            full["symbols"]["s1"].is_string(),
            "the preamble names the path: {full}"
        );
        let compact = turn.answers[0].1.as_ref().expect("ok").as_value();
        assert!(
            compact["symbols"].is_null(),
            "compact answers stay unshortened: {compact}"
        );
        assert_ne!(
            compact["diags"][0]["file"], "s1",
            "the compact row keeps the full path"
        );
    }

    /// Epoch cancellation, deterministically: a request
    /// superseded by `dartq/cancel` drops at the drain and answers
    /// cancelled with no result, while the overlay edit sharing the batch
    /// still lands (writes carry no ids) — and the publish the cancelled
    /// read was carrying is re-stamped onto a zero-request read, so the
    /// clear push reaches the client in the same turn even if it goes
    /// silent afterwards.
    #[test]
    fn cancel_drops_queued_reads_but_writes_and_publishes_survive() {
        let (workspace, mut session) = fixture("cancel-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // Request + edit + cancel in one batch, then silence.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        fs::write(&main, CLEAN_MAIN).expect("rewrite on disk");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        session.cancel_request(&RequestId::Num(2));
        let turn = session.service();

        let [(id, answer)] = turn.answers.as_slice() else {
            panic!("one request, one answer: {:?}", turn.answers);
        };
        assert_eq!(*id, RequestId::Num(2));
        assert!(
            matches!(answer, Err(SessionError::Cancelled)),
            "the stale request answers cancelled: {answer:?}"
        );
        assert_eq!(
            turn.publishes.len(),
            1,
            "the write's clear push survives the cancel: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].diagnostics, [] as [wire::Diagnostic; 0]);

        // A follow-up analysis over the unchanged set publishes nothing —
        // the push face is pure diff — but still answers the clean view.
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "the unchanged set stays diff-suppressed: {:?}",
            turn.publishes
        );
        let view = turn.answers[0]
            .1
            .as_ref()
            .expect("post-write answer")
            .as_value();
        let entries = view["diags"].as_array().expect("diagnostics array");
        assert!(entries.is_empty(), "post-write view: {entries:?}");
    }

    /// The open-file half of the publish contract (the analysis-completion
    /// The publish face is a pure diff: a clean file's sweep publishes
    /// nothing, an edit that lands clean pushes exactly one empty set (the
    /// set replaces the client's rows), and the same unchanged set never
    /// republishes.
    #[test]
    fn a_clean_files_push_is_one_empty_set_then_suppressed() {
        let (workspace, mut session) = fixture_with("open-clean-publish-unit", CLEAN_MAIN);
        let uri = uri::from_path(&workspace.path("lib/main.dart"));
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "the clean sweep publishes nothing: {:?}",
            turn.publishes
        );

        // Re-break on disk: the error's rows push once, then the unchanged
        // set suppresses on every later drain.
        fs::write(&main, BROKEN_MAIN).expect("break on disk");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the re-broken file pushes its rows: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].uri, uri);
        assert_eq!(turn.publishes[0].diagnostics.len(), 1);

        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "an unchanged set never republishes: {:?}",
            turn.publishes
        );
    }

    /// The first batch's cancel race (#1364): the startup sweep queues the
    /// initial read, one request attaches to it, and its `dartq/cancel`
    /// lands before the first drain — a legal order. With no survivors
    /// and no staged write the read still survives (the sweep stamped
    /// publish duty): its zero-request base analysis runs, and a client
    /// that then goes quiet still receives the workspace's first publish.
    #[test]
    fn the_first_batch_cancel_still_delivers_the_sweeps_initial_publish() {
        let (workspace, mut session) = fixture("first-batch-cancel-unit");
        let uri = crate::uri::from_path(&workspace.path("lib/main.dart"));

        // The whole first batch before any drain: sweep, request, cancel.
        session.sweep().expect("sweep");
        session.queue_command(
            RequestId::Num(1),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        session.cancel_request(&RequestId::Num(1));
        let turn = session.service();

        let [(id, answer)] = turn.answers.as_slice() else {
            panic!("one request, one answer: {:?}", turn.answers);
        };
        assert_eq!(*id, RequestId::Num(1));
        assert!(
            matches!(answer, Err(SessionError::Cancelled)),
            "the stale request answers cancelled: {answer:?}"
        );
        assert_eq!(
            turn.publishes.len(),
            1,
            "the sweep's initial publish survives the cancel: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].uri, uri);
        assert!(
            !turn.publishes[0].diagnostics.is_empty(),
            "the seeded error's rows: {:?}",
            turn.publishes[0]
        );
    }

    /// The publish predicate is a pure diff against the baseline: an
    /// unchanged diagnostic set never republishes, whatever the file's
    /// write history — only a real row change pushes.
    #[test]
    fn publishes_are_pure_diffs_against_the_baseline() {
        let (workspace, mut session) = fixture("open-publish-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the sweep publishes the seeded error"
        );

        // Unchanged: the diff suppression holds.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "an unchanged set stays suppressed: {:?}",
            turn.publishes
        );

        // A synced rewrite of the SAME broken bytes is a content-identical
        // write: still nothing to push.
        fs::write(&main, BROKEN_MAIN).expect("same bytes on disk");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "a same-content write pushes nothing: {:?}",
            turn.publishes
        );

        // A real change: the clean set replaces the error's rows once,
        // then suppression resumes.
        fs::write(&main, CLEAN_MAIN).expect("rewrite on disk");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the clear push: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].diagnostics, [] as [wire::Diagnostic; 0]);
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "suppression resumes after the diff drained: {:?}",
            turn.publishes
        );
    }

    /// The fix dispatch leaves the main loop (the #682 P2 residual): the
    /// drain stages the dispatch — one `dartq/fixProgress` notice, no
    /// answer — and the answer arrives through the completion drain, after
    /// which the host set is home and the slot is free.
    #[test]
    fn fix_stages_at_drain_and_answers_at_completion() {
        let (workspace, mut session) = fixture("fix-stage-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        session.queue_fix(
            RequestId::Num(2),
            FixJob::Fix {
                paths: vec![main],
                verbosity: Verbosity::Compact,
                role: dartq_commands::fix::FixRole::Primary,
            },
        );
        let turn = session.service();
        assert!(
            turn.answers.is_empty(),
            "the dispatch never holds the drain: {:?}",
            turn.answers
        );
        assert_eq!(turn.notifications.len(), 1, "one progress notice");
        assert_eq!(turn.notifications[0].method, "dartq/fixProgress");
        assert_eq!(
            turn.notifications[0].params.as_ref().expect("params")["id"].as_i64(),
            Some(2),
            "the notice names its request"
        );
        assert!(session.fix_running.is_some(), "the slot is owned");

        let turn = wait_fix(&mut session);
        let [(id, answer)] = turn.answers.as_slice() else {
            panic!("one answer: {:?}", turn.answers);
        };
        assert_eq!(*id, RequestId::Num(2));
        let answer = answer.as_ref().expect("the fix answers").as_value();
        assert_eq!(answer["v"], serde_json::json!(commands::SCHEMA_VERSION));
        assert!(answer["files"].is_array(), "the patch document: {answer}");
        assert!(session.fix_running.is_none(), "the mail freed the slot");
        assert!(session.fix_hosts.is_some(), "the host set came home");
    }

    /// A panic inside the fix worker (#947 F5) answers an internal error
    /// through the completion mail instead of killing the thread with the
    /// slot occupied: the slot frees, the host set comes home, and the next
    /// dispatch runs clean — the crate's containment contract applied to
    /// the off-loop dispatch.
    #[test]
    fn fix_worker_panic_answers_internal_error_and_frees_the_slot() {
        let (workspace, mut session) = fixture("fix-panic-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        session.queue_fix(RequestId::Num(2), FixJob::Panics);
        let turn = session.service();
        assert_eq!(
            turn.notifications.len(),
            1,
            "the dispatch left the loop: {:?}",
            turn.notifications
        );
        assert!(session.fix_running.is_some(), "the slot is owned");

        let turn = wait_fix(&mut session);
        let [(id, answer)] = turn.answers.as_slice() else {
            panic!("one answer: {:?}", turn.answers);
        };
        assert_eq!(*id, RequestId::Num(2));
        assert!(
            matches!(answer, Err(SessionError::Internal(message)) if message.contains("panicked")),
            "the panic answered an internal error: {answer:?}"
        );
        assert!(
            session.fix_running.is_none(),
            "the panic mail freed the slot"
        );
        assert!(
            session.fix_hosts.is_some(),
            "the host set came home through the panic mail"
        );

        // The session survives: the next fix dispatches and answers clean.
        session.queue_fix(
            RequestId::Num(3),
            FixJob::Fix {
                paths: vec![main],
                verbosity: Verbosity::Compact,
                role: dartq_commands::fix::FixRole::Primary,
            },
        );
        let _ = session.service();
        let turn = wait_fix(&mut session);
        assert_eq!(turn.answers.len(), 1);
        assert!(
            turn.answers[0].1.is_ok(),
            "the follow-up fix ran clean: {:?}",
            turn.answers[0]
        );
    }

    /// Cancelling a staged fix voids it like a read (the epoch bump is the
    /// free cancel) while the co-rider sharing the batch still answers —
    /// the cancel's re-stamp kept it.
    #[test]
    fn cancel_voids_a_staged_fix_but_not_its_co_riders() {
        let (workspace, mut session) = fixture("fix-cancel-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        session.queue_fix(
            RequestId::Num(2),
            FixJob::Fix {
                paths: vec![workspace.path("lib/main.dart")],
                verbosity: Verbosity::Compact,
                role: dartq_commands::fix::FixRole::Primary,
            },
        );
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        session.cancel_request(&RequestId::Num(2));
        let turn = session.service();

        assert_eq!(turn.answers.len(), 2, "fix cancelled, analyze alive");
        assert_eq!(turn.answers[0].0, RequestId::Num(2));
        assert!(
            matches!(turn.answers[0].1, Err(SessionError::Cancelled)),
            "the staged fix answers cancelled: {:?}",
            turn.answers[0]
        );
        assert_eq!(turn.answers[1].0, RequestId::Num(3));
        assert!(
            turn.answers[1].1.is_ok(),
            "the co-rider survived the re-stamp: {:?}",
            turn.answers[1]
        );
        assert!(
            turn.notifications.is_empty(),
            "no dispatch, no progress notice"
        );
        assert!(session.fix_running.is_none());
        assert!(session.fixes.is_empty(), "the job left with the cancel");
    }

    /// Cancelling a read that co-rides a staged fix on the default context
    /// must not orphan the fix: the epoch bump voids the fix job's stamp
    /// too (it rides the same context), so the shared re-stamp has to cover
    /// it — otherwise the job drops at the drain with its cookie dead
    /// (never dispatches, never answers, holds its `fixes` entry forever).
    #[test]
    fn cancel_of_a_co_riding_read_keeps_the_staged_fix_alive() {
        let (workspace, mut session) = fixture("fix-read-cancel-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        session.queue_fix(
            RequestId::Num(2),
            FixJob::Fix {
                paths: vec![main],
                verbosity: Verbosity::Compact,
                role: dartq_commands::fix::FixRole::Primary,
            },
        );
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        session.cancel_request(&RequestId::Num(3));
        assert_eq!(
            session.fixes.len(),
            1,
            "the cancel targeted the analyze, not the fix"
        );
        let turn = session.service();

        // The cancelled analyze answers; the fix dispatched at the same
        // drain (the progress notice is the dispatch's signature).
        assert_eq!(
            turn.answers.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            [&RequestId::Num(3)],
            "the cancelled analyze: {:?}",
            turn.answers
        );
        assert!(matches!(turn.answers[0].1, Err(SessionError::Cancelled)));
        assert_eq!(
            turn.notifications.len(),
            1,
            "the fix survived the read cancel: {:?}",
            turn.notifications
        );
        assert!(session.fix_running.is_some(), "the job is on the worker");

        let turn = wait_fix(&mut session);
        let [(id, answer)] = turn.answers.as_slice() else {
            panic!("one answer: {:?}", turn.answers);
        };
        assert_eq!(*id, RequestId::Num(2));
        assert!(
            answer
                .as_ref()
                .is_ok_and(|payload| payload.as_value()["files"].is_array()),
            "the re-stamped fix answers: {answer:?}"
        );
        assert!(session.fixes.is_empty(), "the job left with the dispatch");
    }

    /// A duplicate cancel of a running dispatch is ignored (the
    /// already-answered rule): the first cancel queued the
    /// answer, the second must not queue another — two `Cancelled` answers
    /// for one id would violate JSON-RPC.
    #[test]
    fn double_cancel_of_a_running_dispatch_answers_once() {
        let (workspace, mut session) = fixture("fix-double-cancel-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        session.queue_fix(
            RequestId::Num(2),
            FixJob::Fix {
                paths: vec![workspace.path("lib/main.dart")],
                verbosity: Verbosity::Compact,
                role: dartq_commands::fix::FixRole::Primary,
            },
        );
        let turn = session.service();
        assert!(turn.answers.is_empty());
        assert!(session.fix_running.is_some(), "the dispatch is running");

        session.cancel_request(&RequestId::Num(2));
        session.cancel_request(&RequestId::Num(2));
        let turn = session.service();
        assert_eq!(
            turn.answers.len(),
            1,
            "one cancel, one answer: {:?}",
            turn.answers
        );
        assert_eq!(turn.answers[0].0, RequestId::Num(2));
        assert!(matches!(turn.answers[0].1, Err(SessionError::Cancelled)));

        // The worker's late completion drops (the run was cancelled): the
        // slot frees without a second answer for the id.
        let deadline = Instant::now() + Duration::from_secs(30);
        while session.fix_running.is_some() {
            assert!(Instant::now() < deadline, "the dispatch never finished");
            let turn = session.complete_fix(None);
            assert!(
                turn.answers.is_empty(),
                "a cancelled dispatch never answers: {:?}",
                turn.answers
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert!(session.fix_hosts.is_some(), "the host set came home");
    }

    /// A single cancel of a running dispatch mirrors the budget-expiry
    /// path end to end: exactly one `Cancelled` answer at the next drain,
    /// an empty follow-up drain (one cancel, one answer), a read staged in
    /// the same window answers untouched — this cancel arm never bumps the
    /// epoch, so nothing re-stamps — and the abandoned worker's late mail
    /// drops with the host set coming home.
    #[test]
    fn cancel_of_a_running_dispatch_answers_once_and_keeps_co_riders() {
        let (workspace, mut session) = fixture("fix-run-cancel-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // The dispatch leaves the loop; the cancel lands while the worker
        // owns the slot.
        session.queue_fix(
            RequestId::Num(2),
            FixJob::Fix {
                paths: vec![main],
                verbosity: Verbosity::Compact,
                role: dartq_commands::fix::FixRole::Primary,
            },
        );
        let turn = session.service();
        assert!(turn.answers.is_empty(), "{:?}", turn.answers);
        assert!(session.fix_running.is_some(), "the dispatch is running");
        session.cancel_request(&RequestId::Num(2));

        // A read queued in the same window keeps its stamp (no epoch bump
        // on this arm) and answers alongside the cancelled id.
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert_eq!(
            turn.answers.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            [&RequestId::Num(2), &RequestId::Num(3)],
            "the cancelled id first, the untouched read after: {:?}",
            turn.answers
        );
        assert!(matches!(turn.answers[0].1, Err(SessionError::Cancelled)));
        assert!(
            turn.answers[1].1.is_ok(),
            "the read never re-stamped, never lost: {:?}",
            turn.answers[1]
        );
        let turn = session.service();
        assert!(
            turn.answers.is_empty(),
            "one cancel, one answer — no duplicate: {:?}",
            turn.answers
        );

        // The late mail drops (the run was cancelled): the slot frees
        // without a second answer, and the host set comes home.
        let deadline = Instant::now() + Duration::from_secs(30);
        while session.fix_running.is_some() {
            assert!(Instant::now() < deadline, "the dispatch never finished");
            let turn = session.complete_fix(None);
            assert!(
                turn.answers.is_empty(),
                "a cancelled dispatch never answers: {:?}",
                turn.answers
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert!(session.fix_hosts.is_some(), "the host set came home");
    }

    /// One dispatch at a time: a fix staging while the slot is owned
    /// re-stages at its drain (no second dispatch), and the completion
    /// drain frees the slot, answers the first, and dispatches the second.
    #[test]
    fn fix_dispatches_serialize_on_the_single_slot() {
        let (workspace, mut session) = fixture("fix-serialize-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        session.queue_fix(
            RequestId::Num(2),
            FixJob::Fix {
                paths: vec![main.clone()],
                verbosity: Verbosity::Compact,
                role: dartq_commands::fix::FixRole::Primary,
            },
        );
        let turn = session.service();
        assert_eq!(turn.notifications.len(), 1, "the first job dispatches");

        // The second fix stages while the slot is owned: its drain
        // re-stages it — no dispatch, no answer.
        session.queue_fix(
            RequestId::Num(3),
            FixJob::Fix {
                paths: vec![main],
                verbosity: Verbosity::Compact,
                role: dartq_commands::fix::FixRole::Primary,
            },
        );
        let turn = session.service();
        assert!(turn.answers.is_empty(), "{:?}", turn.answers);
        assert!(
            turn.notifications.is_empty(),
            "the second job waits for the slot"
        );

        // The completion frees the slot: the drain rides the same wake,
        // answers the first job, and dispatches the second.
        let turn = wait_fix(&mut session);
        assert_eq!(turn.answers.len(), 1);
        assert_eq!(turn.answers[0].0, RequestId::Num(2));
        assert_eq!(
            turn.notifications.len(),
            1,
            "the second job dispatches at the completion"
        );

        let turn = wait_fix(&mut session);
        assert_eq!(turn.answers.len(), 1);
        assert_eq!(turn.answers[0].0, RequestId::Num(3));
    }

    /// Spins the completion drain until the in-flight dispatch's answer
    /// lands (the worker is off-loop; its mail takes a thread hop).
    fn wait_fix(session: &mut Session) -> Turn {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let turn = session.complete_fix(None);
            if !turn.answers.is_empty() {
                return turn;
            }
            assert!(Instant::now() < deadline, "the fix completion never landed");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// The slow-plugin worst case (the #682 P2 acceptance): a plugin that
    /// stalls far past the dispatch budget still cannot wedge the session —
    /// the budget answers while the worker runs, reads keep serving, the
    /// abandoned worker's late mail drops without a second answer, the host
    /// set comes home, and the next fix dispatches normally.
    ///
    /// The plugin is an `exe` entrypoint shell script: it handshakes in
    /// milliseconds and stalls only inside `request/fixes`, so the budget
    /// fires on the stall itself — never on how long a VM takes to start.
    #[cfg(unix)]
    #[test]
    #[expect(clippy::too_many_lines)] // the live slow-plugin scenario drives the full fix-budget lifecycle
    fn fix_budget_answers_a_slow_plugin_and_the_session_survives() {
        use std::os::unix::fs::PermissionsExt;

        let (workspace, mut session) = fixture("fix-budget-unit");
        session.set_fix_budget(Duration::from_secs(2));

        // The session budget (2 s) answers the client; the manifest's
        // callback budget (4 s, no retries) ends the abandoned worker. The
        // budget sits well above the worker's plugin-free cost (engine run
        // plus host spawn, ~0.6 s in a debug build) so only the stall can
        // trip it — the frame log pins that the stall was in flight.
        let plugin = workspace.root.join("plugins/slow");
        let frames = plugin.join("frames.log");
        fs::create_dir_all(plugin.join("bin")).expect("plugin bin");
        fs::write(
            plugin.join("dartq_plugin.json"),
            r#"{"name": "slow", "version": "0.1.0", "entrypoint": "bin/slow",
                "entrypoint_kind": "exe", "capabilities": ["fix"],
                "timeouts": {"callback_ms": 4000, "request_ms": 4000, "request_retries": 0}}"#,
        )
        .expect("manifest");
        let script = plugin.join("bin/slow");
        // The handshake reply, then: an analyze cycle answers one
        // diagnostic (the analyze face waits for a plugin's output), and
        // `request/fixes` stalls — the stall detaches from every inherited
        // stream, so an orphaned sleep holds no pipe the core reads.
        let body = r#"#!/bin/sh
read line
printf '%s\n' '{"schema_version":1,"id":1,"method":"initialize","params":{"protocol_version":1,"capabilities":["fix"]}}'
while read line; do
  case "$line" in
    *'"notification/engine_diagnostics"'*)
      printf '%s\n' '{"schema_version":1,"id":null,"method":"notification/diagnostic","params":{"file":"MAIN","severity":"info","code":"seen","message":"seen","offset":0,"length":0}}';;
    *'"request/fixes"'*)
      printf '%s\n' "$line" >> 'FRAMES'
      sleep 30 </dev/null >/dev/null 2>&1;;
  esac
done
"#
        .replace("MAIN", &workspace.path("lib/main.dart").display().to_string())
        .replace("FRAMES", &frames.display().to_string());
        fs::write(&script, body).expect("plugin script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
        // One lint hit on the face's target is what schedules the
        // `request/fixes` round trip the plugin stalls in: with no
        // `analysis_options.yaml` no lint runs, and with zero lint hits the
        // worker never contacts the plugin at all.
        fs::write(
            workspace.path("analysis_options.yaml"),
            "linter:\n  rules:\n    - camel_case_types\n",
        )
        .expect("options");
        fs::write(
            workspace.path("lib/main.dart"),
            "class a {}\nvoid main() {}\n",
        )
        .expect("lint-hit target");

        session.sweep().expect("sweep");
        let _ = session.service();

        session.queue_fix(
            RequestId::Num(2),
            FixJob::Fix {
                paths: vec![workspace.path("lib/main.dart")],
                verbosity: Verbosity::Compact,
                role: dartq_commands::fix::FixRole::Primary,
            },
        );
        let turn = session.service();
        assert_eq!(
            turn.notifications.len(),
            1,
            "the dispatch leaves the loop: {:?}",
            turn.notifications
        );

        // The budget answers while the worker still owns the hosts.
        let deadline = Instant::now() + Duration::from_secs(30);
        let budget_answered = loop {
            let turn = session.complete_fix(None);
            if let [(_, answer)] = turn.answers.as_slice() {
                break matches!(answer,
                    Err(SessionError::Internal(message)) if message.contains("budget"));
            }
            assert!(
                Instant::now() < deadline,
                "the budget expiry never answered"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            budget_answered,
            "the budget expiry answers an internal error naming the budget"
        );
        let stalled = fs::read_to_string(&frames).unwrap_or_default();
        assert!(
            stalled.contains("request/fixes"),
            "the budget fired while the plugin stalled in `request/fixes`: {stalled:?}"
        );

        // The loop keeps serving reads while the dispatch lingers.
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.answers[0].1.is_ok(),
            "the session is not wedged: {:?}",
            turn.answers
        );

        // The abandoned worker finishes (its manifest's request budget
        // kills the stall), the late mail drops, the hosts come home, and
        // the next fix dispatches normally.
        let deadline = Instant::now() + Duration::from_mins(1);
        while session.fix_running.is_some() {
            assert!(
                Instant::now() < deadline,
                "the abandoned dispatch never finished"
            );
            let _ = session.complete_fix(None);
            thread::sleep(Duration::from_millis(50));
        }
        session.queue_fix(
            RequestId::Num(4),
            FixJob::Fix {
                paths: vec![workspace.path("lib/main.dart")],
                verbosity: Verbosity::Compact,
                role: dartq_commands::fix::FixRole::Primary,
            },
        );
        let turn = session.service();
        assert_eq!(
            turn.notifications.len(),
            1,
            "the host set serves again: {:?}",
            turn.notifications
        );
        let turn = wait_fix(&mut session);
        assert_eq!(turn.answers[0].0, RequestId::Num(4));
        assert!(
            turn.answers[0].1.is_ok(),
            "the follow-up fix answers: {:?}",
            turn.answers
        );
    }

    /// Cancel partitions the coalesced read per id: the cancelled request
    /// answers cancelled, its co-rider survives on the re-stamped read and
    /// answers with the real analysis.
    #[test]
    fn cancel_partitions_the_coalesced_read() {
        let (_workspace, mut session) = fixture("cancel-partition-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        // Two analyses coalesce onto one read; cancelling one spares the
        // other.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        session.cancel_request(&RequestId::Num(2));
        let turn = session.service();

        assert!(
            turn.publishes.is_empty(),
            "nothing changed since the sweep: {:?}",
            turn.publishes
        );
        assert_eq!(
            turn.answers.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            [&RequestId::Num(2), &RequestId::Num(3)],
            "cancelled answers first, survivor after"
        );
        assert!(
            matches!(&turn.answers[0].1, Err(SessionError::Cancelled)),
            "the cancelled id: {:?}",
            turn.answers[0]
        );
        let view = turn.answers[1]
            .1
            .as_ref()
            .expect("survivor answers Ok")
            .as_value();
        let entries = view["diags"].as_array().expect("diagnostics array");
        assert!(
            entries
                .iter()
                .any(|entry| entry["code"] == "uri_does_not_exist"),
            "the survivor got the real analysis: {entries:?}"
        );
    }

    /// Cancelling an unknown id, or one that already answered, is silently
    /// ignored: no cancelled answer, no state change.
    #[test]
    fn cancel_of_unknown_or_answered_id_is_ignored() {
        let (_workspace, mut session) = fixture("cancel-ignore-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        // Unknown id while a read is queued: the queued request still
        // answers normally.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        session.cancel_request(&RequestId::Num(99));
        let turn = session.service();
        assert_eq!(
            turn.answers.len(),
            1,
            "only the queued request: {:?}",
            turn.answers
        );
        assert!(turn.answers[0].1.is_ok(), "the cancel never landed");

        // An id that already answered: the read drained; the cancel is a
        // no-op and the next analysis still answers.
        session.cancel_request(&RequestId::Num(2));
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert_eq!(
            turn.answers.len(),
            1,
            "only the new request: {:?}",
            turn.answers
        );
        assert_eq!(turn.answers[0].0, RequestId::Num(3));
        assert!(turn.answers[0].1.is_ok());
    }

    /// Staged edits merge last-wins per path (#347): three batched syncs of
    /// one file stage ONE whole-text op, not three —
    /// and the batch publishes exactly what a single edit would (the
    /// terminal state is order-independent for distinct paths, so the
    /// earlier same-path ops are unobservable).
    #[test]
    fn staged_edits_of_one_file_merge_last_wins() {
        let (workspace, mut session) = fixture("staged-merge-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // Three sync payloads land inside one batch window: three staged
        // sets before the drain (the sync intake's `stage` half — the disk
        // bytes stay the seeded BROKEN_MAIN while the staged texts are the
        // payloads).
        session.stage(OverlayChange::Set {
            path: main.clone(),
            bytes: b"}\n".to_vec(),
        });
        session.stage(OverlayChange::Set {
            path: main.clone(),
            bytes: b")\n".to_vec(),
        });
        session.stage(OverlayChange::Set {
            path: main.clone(),
            bytes: CLEAN_MAIN.as_bytes().to_vec(),
        });
        session.ensure_write();
        session.ensure_read(session.default_context, Tier::Normal);
        assert_eq!(
            session.staged.len(),
            1,
            "same-path ops converge to the last text"
        );

        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "one batch, one push — as if a single clean edit arrived: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].diagnostics, [] as [wire::Diagnostic; 0]);

        // The survivor is the LAST text: an earlier broken one winning
        // would surface syntax diagnostics here.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let view = turn.answers[0]
            .1
            .as_ref()
            .expect("post-batch answer")
            .as_value();
        let entries = view["diags"].as_array().expect("diagnostics array");
        assert!(
            entries.is_empty(),
            "the last edit is the applied one: {entries:?}"
        );
    }

    /// Watch intake (`--watch`): an on-disk
    /// rewrite synced through [`Session::queue_disk_changes`] re-analyzes
    /// and publishes the clean set, and a vanished file stages a removal,
    /// so the file drops out of the view and its diagnostics vanish
    /// (absence semantics; the
    /// analysis's content check stays the truth). Nothing staged
    /// (every path unreadable) enqueues nothing.
    #[test]
    fn watch_disk_changes_sync_analyze_and_remove() {
        let (workspace, mut session) = fixture("watch-sync-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let turn = session.service();
        assert_eq!(turn.publishes.len(), 1, "the seeded error publishes");

        // A disk rewrite synced in: analyzed Normal-tier, one clear push.
        fs::write(&main, CLEAN_MAIN).expect("rewrite on disk");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        let turn = session.service();
        assert_eq!(turn.publishes.len(), 1, "the clear push");
        assert_eq!(turn.publishes[0].diagnostics, [] as [wire::Diagnostic; 0]);

        // A file deleted since the event: the overlay drops it, the file's
        // diagnostics vanish, and — the baseline already being empty — no
        // push goes out.
        fs::remove_file(&main).expect("delete on disk");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "an absent file has nothing to push: {:?}",
            turn.publishes
        );
        // The removal really landed: a fresh request answers without the
        // file's diagnostics.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let view = turn.answers[0]
            .1
            .as_ref()
            .expect("post-removal answer")
            .as_value();
        let entries = view["diags"].as_array().expect("diagnostics array");
        assert!(
            entries.iter().all(|entry| !entry["file"]
                .as_str()
                .is_some_and(|file| file.ends_with("main.dart"))),
            "the deleted file has no diagnostics: {entries:?}"
        );

        // An unreadable path stages nothing: no write, no read, no turn
        // work (the next analysis still answers).
        session
            .queue_disk_changes(&[workspace.path("lib/nope-beyond-workspace.rs")])
            .expect("sync admits");
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "nothing new to publish: {:?}",
            turn.publishes
        );
        assert_eq!(turn.answers.len(), 1, "only the request ran");
    }

    /// Pin for the removal face of the two per-file tables: a removed file's
    /// publish-baseline entry (`published`) and delta cursor (`changed`)
    /// drop at the removal turn — watch churn must not accumulate per-file
    /// entries for the session's life. The diagnosed file's clearing push
    /// still rides the removal turn's diff (the baseline drops only after
    /// it), and a turn without removals leaves both tables untouched.
    #[test]
    fn removal_drops_the_publish_baseline_and_delta_cursor() {
        let (workspace, mut session) = fixture("removal-drop-unit");
        let main = workspace.path("lib/main.dart");
        let extra = workspace.path("lib/extra.dart");

        session.sweep().expect("sweep");
        let turn = session.service();
        assert_eq!(turn.publishes.len(), 1, "the seeded error publishes");

        let main_file = session
            .engine(session.default_context)
            .file_table()
            .try_file_id(&main)
            .expect("the seeded file is interned");
        assert!(
            session
                .published
                .get(&main_file)
                .is_some_and(|rows| !rows.is_empty()),
            "the diagnosed file holds a non-empty baseline"
        );

        // A watch-written file enters the delta cursor (the sweep alone
        // never touches it — only explicit writes do).
        fs::write(&extra, CLEAN_MAIN).expect("create on disk");
        session
            .queue_disk_changes(std::slice::from_ref(&extra))
            .expect("sync admits");
        let _ = session.service();
        assert!(
            session.changed.contains_key(&extra),
            "the explicit write gained a cursor"
        );

        // Deleting both in one turn: the diagnosed file's clearing push
        // rides the diff, then both removed entries leave their tables.
        fs::remove_file(&main).expect("delete on disk");
        fs::remove_file(&extra).expect("delete on disk");
        session
            .queue_disk_changes(&[main.clone(), extra.clone()])
            .expect("sync admits");
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the clearing push for the diagnosed file: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].diagnostics, [] as [wire::Diagnostic; 0]);
        assert!(
            !session.changed.contains_key(&extra),
            "the removed path left the delta cursor"
        );
        assert!(
            session
                .engine(session.default_context)
                .file_table()
                .try_file_id(&main)
                .is_some_and(|file| !session.published.contains_key(&file)),
            "the removed file's id stays interned (the engine never forgets) \
             while its publish baseline entry is gone"
        );
    }

    /// Re-discovery, additions: a file created after the startup sweep and
    /// synced through [`Session::queue_disk_changes`] enters the analysis —
    /// the sync stages the same set the sweep's discovery takes, so the new
    /// file's own diagnostics surface (publish and analyze entries). The
    /// disk view is not frozen at the sweep.
    #[test]
    fn watch_sync_brings_new_files_into_analysis() {
        let (workspace, mut session) = fixture("watch-new-file-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        let extra = workspace.path("lib/extra.dart");
        fs::write(&extra, "import 'also_missing.dart';\nvoid main() {}\n").expect("create");
        session
            .queue_disk_changes(std::slice::from_ref(&extra))
            .expect("sync admits");
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "only the new file pushes: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].uri, uri::from_path(&extra));
        assert!(
            !turn.publishes[0].diagnostics.is_empty(),
            "the new file was analyzed, not merely interned"
        );

        // The file is resident: a fresh analyze answers its rows too.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let view = turn.answers[0]
            .1
            .as_ref()
            .expect("analyze answers")
            .as_value();
        let entries = view["diags"].as_array().expect("diagnostics array");
        assert!(
            entries.iter().any(|entry| entry["file"]
                .as_str()
                .is_some_and(|file| file.ends_with("extra.dart"))),
            "the new file's rows are in the merged view: {entries:?}"
        );
    }

    /// Re-discovery under a wholesale change (the git branch-switch shape):
    /// two files swap contents between two ticks, and one sync batch
    /// re-analyzes both — each file's published set is its new content's,
    /// never the swept stale one.
    #[test]
    fn watch_sync_reanalyzes_a_branch_switch_swap() {
        let (workspace, mut session) = fixture_with("watch-swap-unit", CLEAN_MAIN);
        let main = workspace.path("lib/main.dart");
        let other = workspace.path("lib/other.dart");
        fs::write(&other, BROKEN_MAIN).expect("seed other");

        session.sweep().expect("sweep");
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "only the seeded error pushes: {:?}",
            turn.publishes
        );

        // The swap: both contents move in one event burst (the watcher's
        // debounce delivers both paths in one batch).
        fs::write(&main, BROKEN_MAIN).expect("main takes the broken content");
        fs::write(&other, CLEAN_MAIN).expect("other takes the clean content");
        session
            .queue_disk_changes(&[main.clone(), other.clone()])
            .expect("sync admits");
        let turn = session.service();

        assert_eq!(
            turn.publishes.len(),
            2,
            "both files re-analyzed: {:?}",
            turn.publishes
        );
        let by_uri = |path: &PathBuf| {
            let uri = uri::from_path(path);
            turn.publishes
                .iter()
                .find(|push| push.uri == uri)
                .unwrap_or_else(|| panic!("no push for {uri}"))
        };
        assert_eq!(
            by_uri(&main).diagnostics.len(),
            1,
            "main now carries the broken content's rows"
        );
        assert!(by_uri(&other).diagnostics.is_empty(), "other is clean now");
    }

    /// Sync intake has no precedence question left: the base view IS the
    /// disk view, so a synced rewrite lands as the base content — while an
    /// agent overlay masks the base regardless of disk traffic (the base
    /// keeps tracking the disk; the agent's view stays its own).
    #[test]
    fn watch_sync_updates_the_base_but_never_an_agent_view() {
        let (workspace, mut session) = fixture("watch-overlay-precedence-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // A disk rewrite synced in: the base view takes the new bytes.
        fs::write(&main, CLEAN_MAIN).expect("disk rewrite");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the sync publishes the clean set: {:?}",
            turn.publishes
        );
        assert!(
            turn.publishes[0].diagnostics.is_empty(),
            "the synced bytes are the base: {:?}",
            turn.publishes[0]
        );
        assert!(
            answer_codes(&turn.answers[0].1).is_empty(),
            "the base view holds the synced text: {:?}",
            turn.answers[0]
        );

        // An agent overlay: the base tracks the disk through the sync,
        // while the agent's view keeps its own
        // content — disk traffic never leaks into it.
        session
            .set_overlay(
                "A",
                vec![(
                    main.clone(),
                    StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()),
                )],
            )
            .expect("stage A");
        fs::write(&main, SYNTAX_BROKEN).expect("another disk rewrite");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        let (id_a, a) = check_request(3, &[workspace.path("lib")], Some("A"), None);
        session.queue_command(id_a, a);
        session.queue_command(
            RequestId::Num(4),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let by_id = |wanted: i64| {
            &turn
                .answers
                .iter()
                .find(|(id, _)| *id == RequestId::Num(wanted))
                .expect("answer present")
                .1
        };
        assert!(
            answer_codes(by_id(4))
                .iter()
                .any(|code| code == "expected_token"),
            "the base view tracks the disk through the sync: {:?}",
            by_id(4)
        );
        assert!(
            answer_codes(by_id(3)).is_empty(),
            "agent A's view is untouched by the disk traffic: {:?}",
            by_id(3)
        );
    }

    /// A refresh sweep under a still-queued write: the staged bytes survive
    /// it — `staged` is intake-side state the discovery pass never touches,
    /// and the write applies at the next drain.
    #[test]
    fn config_refresh_sweep_keeps_a_queued_write() {
        let (workspace, mut session) = fixture("sweep-open-guard-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // An edit still queued (no drain since the stage): the sweep's
        // re-discovery must keep the STAGED bytes, not the resident ones.
        sync_text(&mut session, &main, "void main() {} // v2\n");
        session.sweep().expect("refresh sweep under a queued edit");
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            answer_codes(&turn.answers[0].1).is_empty(),
            "the queued edit survived the refresh sweep: {:?}",
            turn.answers[0]
        );
    }

    /// The read task converts each diagnostic exactly once (#347): the
    /// publish plan and the analyze entries share one conversion pass (the
    /// pre-#347 shape converted twice), and conversion borrows the resident
    /// text — a per-diagnostic whole-file clone would register on the bulk
    /// allocation probe.
    #[test]
    fn read_turn_converts_once_and_never_clones_file_text() {
        // An 8 KiB broken file: the whole text is bulk-sized, so any
        // per-diagnostic copy would show up in the probe.
        let big_broken = format!("{BROKEN_MAIN}// {}\n", "x".repeat(8 * 1024));
        let (_workspace, mut session) = fixture_with("convert-probe-unit", &big_broken);

        session.sweep().expect("sweep");
        let _ = session.service();

        crate::probe::reset_counters();
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let view = turn.answers[0]
            .1
            .as_ref()
            .expect("analyze answers")
            .as_value();
        let entries = view["diags"].as_array().expect("diagnostics array");
        assert!(
            !entries.is_empty(),
            "the fixture must carry diagnostics for the probe"
        );

        let (conversions, _) = crate::probe::counters();
        assert_eq!(
            conversions,
            entries.len(),
            "one conversion per diagnostic — not one for the publish plan plus one for the \
             entries"
        );

        // Direct conversion allocates nothing bulk-sized: the line index
        // and the text are borrowed, never owned per diagnostic.
        let diagnostics = session
            .analyze(session.default_context)
            .expect("re-analysis");
        crate::probe::arm_bulk();
        for diagnostic in &diagnostics {
            assert!(
                session
                    .convert(session.default_context, diagnostic)
                    .is_some()
            );
        }
        assert_eq!(
            crate::probe::bulk_bytes(),
            0,
            "convert borrows the resident text; a whole-file clone would register"
        );
    }

    /// A `dartq/check` request rides the same read task and epoch machinery
    /// as `dartq/analyze`: a stale epoch aborts at the drain, before the
    /// command executes — the request answers cancelled with no result.
    #[test]
    fn cancel_drops_a_queued_dartq_check_request() {
        let (workspace, mut session) = fixture("cancel-command-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        session.queue_command(
            RequestId::Num(2),
            Request::Check {
                paths: vec![workspace.path("lib")],
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                since: None,
            },
        );
        session.cancel_request(&RequestId::Num(2));
        let turn = session.service();

        assert!(
            turn.publishes.is_empty(),
            "nothing changed since the sweep: {:?}",
            turn.publishes
        );
        let [(id, answer)] = turn.answers.as_slice() else {
            panic!("one request, one answer: {:?}", turn.answers);
        };
        assert_eq!(*id, RequestId::Num(2));
        assert!(
            matches!(answer, Err(SessionError::Cancelled)),
            "the stale dartq/check answers cancelled: {answer:?}"
        );
    }

    /// A `dartq/*` request whose parameters name no valid target answers
    /// `InvalidParams` (the CLI's usage tier over RPC), and the session
    /// stays healthy — a follow-up request answers normally.
    #[test]
    fn dartq_command_usage_failure_answers_invalid_params() {
        let (workspace, mut session) = fixture("command-usage-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        session.queue_command(
            RequestId::Num(2),
            Request::Check {
                paths: vec![workspace.path("lib/nope.dart")],
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                since: None,
            },
        );
        let turn = session.service();
        let [(id, answer)] = turn.answers.as_slice() else {
            panic!("one request, one answer: {:?}", turn.answers);
        };
        assert_eq!(*id, RequestId::Num(2));
        assert!(
            matches!(answer, Err(SessionError::InvalidParams(_))),
            "a missing target is the usage tier: {answer:?}"
        );

        // The session is unharmed: the next command answers normally.
        session.queue_command(
            RequestId::Num(3),
            Request::Check {
                paths: vec![workspace.path("lib")],
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                since: None,
            },
        );
        let turn = session.service();
        assert!(
            turn.answers[0].1.is_ok(),
            "the session answers after a usage-tier failure: {:?}",
            turn.answers
        );
    }

    // -----------------------------------------------------------------------
    // Agent views + session economics
    // -----------------------------------------------------------------------

    /// Agent B's overlay signature — a syntax error the base fixture never
    /// produces.
    const AGENT_B_MAIN: &str = "void b() { z }\n";
    /// A syntactically broken replacement (the M0 disk pipeline reports it).
    const SYNTAX_BROKEN: &str = "void f() { x }\n";

    /// The codes of a check/analyze answer's rows.
    fn answer_codes(answer: &Result<AnswerPayload, SessionError>) -> Vec<String> {
        match answer {
            Ok(payload) => payload.as_value()["diags"]
                .as_array()
                .expect("diagnostics array")
                .iter()
                .map(|row| row["code"].as_str().expect("code").to_owned())
                .collect(),
            Err(error) => panic!("expected diagnostics, got {error}"),
        }
    }

    /// A `dartq/check` request over `paths` (the disk pipeline discovers
    /// them; the agent view filters the engine set by them).
    fn check_request(
        id: i64,
        paths: &[std::path::PathBuf],
        agent: Option<&str>,
        since: Option<u64>,
    ) -> (RequestId, Request) {
        (
            RequestId::Num(id),
            Request::Check {
                paths: paths.to_vec(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: agent.map(str::to_owned),
                context: None,
                since,
            },
        )
    }

    /// A `dartq/impact` request over `target` (the file-level report).
    fn impact_request(
        id: i64,
        target: std::path::PathBuf,
        since: Option<u64>,
    ) -> (RequestId, Request) {
        (
            RequestId::Num(id),
            Request::Impact {
                target,
                symbols: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                since,
            },
        )
    }

    /// The acceptance posture, at session level: two concurrent agent
    /// overlays over one base produce isolated diagnostics, and the base
    /// view is untouched by both.
    #[test]
    fn agent_views_stay_isolated_over_one_base() {
        let (workspace, mut session) = fixture("agent-isolation-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();
        session
            .set_overlay(
                "A",
                vec![(
                    main.clone(),
                    StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()),
                )],
            )
            .expect("stage A");
        session
            .set_overlay(
                "B",
                vec![(main, StagedFile::Bytes(AGENT_B_MAIN.as_bytes().to_vec()))],
            )
            .expect("stage B");

        let (id_a, a) = check_request(2, &[workspace.path("lib")], Some("A"), None);
        let (id_b, b) = check_request(3, &[workspace.path("lib")], Some("B"), None);
        let (id_base, base) = check_request(4, &[workspace.path("lib")], None, None);
        session.queue_command(id_a, a);
        session.queue_command(id_b, b);
        session.queue_command(id_base, base);
        session.queue_command(
            RequestId::Num(5),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();

        assert_eq!(turn.answers.len(), 4, "one answer per request");
        let by_id = |wanted: i64| {
            turn.answers
                .iter()
                .find(|(id, _)| *id == RequestId::Num(wanted))
                .map(|(_, answer)| answer)
                .expect("answer present")
        };
        assert!(
            answer_codes(by_id(2)).is_empty(),
            "agent A's view is clean: {:?}",
            by_id(2)
        );
        assert_eq!(
            answer_codes(by_id(3)),
            ["expected_token", "undefined_identifier"],
            "agent B sees only its own view's errors: {:?}",
            by_id(3)
        );
        assert_eq!(
            answer_codes(by_id(4)),
            ["uri_does_not_exist"],
            "base check reports the fixture's own missing import; both agent overlays stay invisible: {:?}",
            by_id(4)
        );
        assert_eq!(
            answer_codes(by_id(5)),
            ["uri_does_not_exist"],
            "the base engine view is immune to both overlays: {:?}",
            by_id(5)
        );
    }

    /// The plugin feed (#1819): `plugin_overlays` pushes every agent's staged
    /// unsaved text — the same bytes `wear` sets on the engine — canonicalized
    /// (one BOM strip, lossy decode) and sorted for the runtime's config
    /// dedup. A same-path collision across agents resolves last-wins by the
    /// staging cursor, the same rule the write stage applies.
    #[test]
    fn plugin_overlays_feed_the_staged_documents() {
        let (workspace, mut session) = fixture("plugin-overlays-unit");
        let main = workspace.path("lib/main.dart");
        let other = workspace.path("lib/other.dart");

        // Nothing staged: the feed is empty (the plugin-free shape's cost is
        // the agents-table emptiness check).
        assert_eq!(
            session.plugin_overlays(),
            [] as [(std::string::String, std::string::String); 0]
        );

        // Agent A stages `main` with a BOM — the pushed text is the canonical
        // decode, byte-identical to what `wear` hands the engine — and
        // `other` plain. Agent B then re-stages `main`: the later cursor
        // wins the path.
        let bombed = {
            let mut bytes = vec![0xEF, 0xBB, 0xBF];
            bytes.extend_from_slice(b"var a = 1;");
            bytes
        };
        session
            .set_overlay(
                "A",
                vec![
                    (main.clone(), StagedFile::Bytes(bombed)),
                    (other.clone(), StagedFile::Bytes(b"var o = 2;".to_vec())),
                ],
            )
            .expect("stage A");
        session
            .set_overlay(
                "B",
                vec![(main.clone(), StagedFile::Bytes(b"var b = 3;".to_vec()))],
            )
            .expect("stage B");

        let overlays = session.plugin_overlays();
        assert_eq!(
            overlays,
            vec![
                // Sorted by path: `lib/main.dart` < `lib/other.dart`.
                (main.to_string_lossy().into_owned(), "var b = 3;".to_owned(),),
                (
                    other.to_string_lossy().into_owned(),
                    "var o = 2;".to_owned(),
                ),
            ],
            "one entry per staged path, BOM-stripped, last-wins, sorted"
        );

        // Clearing both agents returns the feed to empty — the staged table
        // is the source, not a snapshot.
        session.clear_overlay("A");
        session.clear_overlay("B");
        assert_eq!(
            session.plugin_overlays(),
            [] as [(std::string::String, std::string::String); 0]
        );
    }

    /// The weave carries the staged text to the plugin cycle (#1819's wire
    /// half): a dead plugin still runs the cycle (non-empty set), so the
    /// `CycleContext.overlays` it is handed is readable through the probe —
    /// the staged bytes, canonicalized, not the disk file's.
    #[test]
    fn the_plugin_weave_feeds_the_staged_overlay_content() {
        let (workspace, mut session) = fixture("plugin-weave-overlays-unit");
        let main = workspace.path("lib/main.dart");
        session.inject_plugins(PluginSet::with_dead_plugin("dead", "spawn failed"));
        session
            .set_overlay(
                "A",
                vec![(
                    main.clone(),
                    StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()),
                )],
            )
            .expect("stage");

        session.sweep().expect("sweep");
        let _ = session.service();

        let fed = crate::probe::take_weave_overlays();
        assert_eq!(
            fed,
            vec![(main.to_string_lossy().into_owned(), CLEAN_MAIN.to_owned(),)],
            "the cycle's overlay set is the agent's staged text, never last-saved disk bytes"
        );
    }

    /// Clearing evicts the agent (fail loud on a late request) and the
    /// wear/restore cycle leaves the base view exactly as it was.
    #[test]
    fn overlay_clear_restores_the_base_view() {
        let (workspace, mut session) = fixture("agent-clear-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();
        session
            .set_overlay(
                "A",
                vec![(main, StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()))],
            )
            .expect("stage");

        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: Some("A".into()),
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(answer_codes(&turn.answers[0].1).is_empty(), "A is clean");

        session.clear_overlay("A");
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: Some("A".into()),
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            matches!(&turn.answers[0].1, Err(SessionError::InvalidParams(message))
                if message.contains('A')),
            "a cleared agent answers INVALID_PARAMS: {:?}",
            turn.answers[0]
        );

        // The base view survived the wear/restore cycle byte-for-byte: the
        // seeded error is still the only diagnostic.
        session.queue_command(
            RequestId::Num(4),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert_eq!(
            answer_codes(&turn.answers[0].1),
            ["uri_does_not_exist"],
            "the base view is uncorrupted: {:?}",
            turn.answers[0]
        );
    }

    /// A base change under a live overlay stays fresh: the wear captures
    /// base bytes at drain time (never at stage time), the overlay masks
    /// the base edit for its agent, and clearing the overlay reveals the
    /// edited base. The final leg answers through the engine face
    /// (`dartq/analyze`): the disk-check face reads the worktree — the
    /// same worktree the base sync writes to — so only the staging
    /// distinction (base write vs agent overlay) is under test here.
    #[test]
    fn base_change_under_a_live_overlay_stays_fresh() {
        let (workspace, mut session) = fixture("agent-freshness-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();
        session
            .set_overlay(
                "A",
                vec![(
                    main.clone(),
                    StagedFile::Bytes(SYNTAX_BROKEN.as_bytes().to_vec()),
                )],
            )
            .expect("stage");
        // The base moves AFTER staging: the agent's capture must happen at
        // wear time, so A keeps seeing its own text and the base moves on.
        sync_text(&mut session, &main, CLEAN_MAIN);
        session.queue_command(
            RequestId::Num(2),
            Request::Check {
                paths: vec![workspace.path("lib")],
                format: None,
                verbosity: Verbosity::Compact,
                agent: Some("A".into()),
                context: None,
                since: None,
            },
        );
        let turn = session.service();
        assert_eq!(
            answer_codes(&turn.answers[0].1),
            ["expected_token", "undefined_identifier"],
            "the overlay masks the base edit: {:?}",
            turn.answers[0]
        );

        // Clear: the edited base shows through — clean.
        session.clear_overlay("A");
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            answer_codes(&turn.answers[0].1).is_empty(),
            "the base edit was never clobbered by the wear/restore cycle: {:?}",
            turn.answers[0]
        );
    }

    /// Delta mode: the cursor is per-session monotonic, a delta
    /// answer keeps only rows whose file changed since the cursor, and the
    /// answer echoes the session's current cursor for chaining.
    #[test]
    fn delta_cursor_filters_rows_and_echoes_the_current_cursor() {
        let (workspace, mut session) = fixture("delta-cursor-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        // The edit moves the cursor to 1 and leaves rows behind: a disk
        // rewrite synced through the watch intake (the base check face
        // reads disk, so the rewrite must be on disk for the rows to
        // exist; the sync marks the path changed in the same turn).
        std::fs::write(workspace.path("lib/main.dart"), SYNTAX_BROKEN).expect("rewrite");
        session
            .queue_disk_changes(&[workspace.path("lib/main.dart")])
            .expect("sync admits");

        let (id_all, all) = check_request(2, &[workspace.path("lib")], None, Some(0));
        session.queue_command(id_all, all);
        let (id_current, current) = check_request(3, &[workspace.path("lib")], None, Some(1));
        session.queue_command(id_current, current);
        let (id_base, base) = check_request(4, &[workspace.path("lib")], None, None);
        session.queue_command(id_base, base);
        let turn = session.service();

        let by_id = |wanted: i64| {
            &turn
                .answers
                .iter()
                .find(|(id, _)| *id == RequestId::Num(wanted))
                .expect("answer present")
                .1
        };
        // since=0: the edited file's row stays (the M0 disk pipeline's
        // scan+parse row set); the cursor (1) echoes.
        assert_eq!(answer_codes(by_id(2)), ["expected_token"], "{:?}", by_id(2));
        assert_eq!(
            by_id(2).as_ref().expect("ok").as_value()["since"],
            1,
            "the answer echoes the session's current cursor"
        );
        // since=1: the file's last change IS the cursor — nothing newer.
        assert!(
            answer_codes(by_id(3)).is_empty(),
            "a delta at the current cursor is empty: {:?}",
            by_id(3)
        );
        assert_eq!(by_id(3).as_ref().expect("ok").as_value()["since"], 1);
        // No `since`: the full answer, no cursor field.
        assert_eq!(answer_codes(by_id(4)), ["expected_token"]);
        assert!(
            by_id(4)
                .as_ref()
                .expect("ok")
                .as_value()
                .get("since")
                .is_none(),
            "a full answer carries no cursor"
        );
    }

    /// The report-carrying delta filters vs the locator (#2613): the
    /// impact report's rows spell their file references root-relative
    /// inside the analysis root (`sym`'s `label|name` labels likewise),
    /// while the changed table keys on the session's absolute paths — the
    /// lookup key re-joins a relative tail against the workspace root
    /// (`commands::delta_key`). The bare relative spelling missed the table
    /// and silently dropped every in-root row from the delta answer.
    #[test]
    fn the_delta_filters_rejoin_located_rows_against_the_workspace_root() {
        let (workspace, mut session) = fixture("delta-located-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();
        // The edit moves the cursor to 1; main.dart is the delta's file.
        // (The fixture imports nothing and nothing imports it, so the
        // report's affected closure is empty — the changed-symbol section
        // is the row set this pins.)
        sync_text(&mut session, &main, CLEAN_MAIN);

        let (id_all, all) = impact_request(2, main.clone(), Some(0));
        session.queue_command(id_all, all);
        let (id_current, current) = impact_request(3, main, Some(1));
        session.queue_command(id_current, current);
        let turn = session.service();

        let by_id = |wanted: i64| {
            &turn
                .answers
                .iter()
                .find(|(id, _)| *id == RequestId::Num(wanted))
                .expect("answer present")
                .1
        };
        let syms = |answer: &Result<AnswerPayload, SessionError>| {
            answer.as_ref().expect("the impact answer is ok").as_value()["sym"]
                .as_array()
                .expect("the changed-symbol rows")
                .clone()
        };
        // since=0: the edited file's changed-symbol row survives the
        // filter, its label the located spelling — the re-join resolved
        // it back to the changed table's absolute key.
        let all_syms = syms(by_id(2));
        assert!(
            all_syms.iter().any(|row| row["sym"]
                .as_str()
                .is_some_and(|symbol| symbol.starts_with("lib/main.dart|"))),
            "the edited in-root row survives the delta filter: {all_syms:?}"
        );
        assert_eq!(
            by_id(2).as_ref().expect("ok").as_value()["since"],
            1,
            "the delta answer echoes the session's current cursor"
        );
        // since=1 (the current cursor): nothing is newer — the same row
        // drops, so the re-join is a lookup key, not a keep-all.
        assert!(
            syms(by_id(3)).is_empty(),
            "nothing is newer than the current cursor: {:?}",
            by_id(3)
        );
    }

    /// A base write always drains its publish diff in the base view — even
    /// when the only requests riding the read want an agent view (the
    /// zero-request base analysis), and an agent view never publishes.
    #[test]
    fn base_publish_drains_when_only_agent_requests_ride_the_read() {
        let (workspace, mut session) = fixture("agent-publish-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();
        // Agent A's overlay carries a syntax error; the base edit cleans
        // the file. If the publish leaked A's view, the push would carry
        // `expected_token` instead of the base clear.
        session
            .set_overlay(
                "A",
                vec![(
                    main.clone(),
                    StagedFile::Bytes(AGENT_B_MAIN.as_bytes().to_vec()),
                )],
            )
            .expect("stage");
        let (id_a, a) = check_request(2, &[workspace.path("lib")], Some("A"), None);
        session.queue_command(id_a, a);
        sync_text(&mut session, &main, CLEAN_MAIN);
        let turn = session.service();

        assert_eq!(
            turn.publishes.len(),
            1,
            "the base edit's clear push drains: {:?}",
            turn.publishes
        );
        assert!(
            turn.publishes[0].diagnostics.is_empty(),
            "the push is the base view, never the agent's rows: {:?}",
            turn.publishes[0]
        );
        assert_eq!(
            answer_codes(&turn.answers[0].1),
            ["expected_token", "undefined_identifier"],
            "agent A still answers its own (masking) view: {:?}",
            turn.answers[0]
        );
    }

    /// A panicking read group (the containment boundary; daemon-audit
    /// finding 5) answers its requests `INTERNAL_ERROR` instead of killing
    /// the process, and the next turn answers normally — with the deferred
    /// publish diff still draining.
    #[test]
    fn a_panicking_read_answers_internal_error_and_the_session_survives() {
        let (workspace, mut session) = fixture("panic-boundary-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // The panicked turn carries a real pending diff: the write applies
        // (the diff becomes due), then the read group panics before it can
        // plan the publishes.
        sync_text(&mut session, &main, CLEAN_MAIN);
        crate::probe::arm_read_panic();
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "the panicked read planned no publishes: {:?}",
            turn.publishes
        );
        assert!(
            matches!(&turn.answers[0].1, Err(SessionError::Internal(message))
                if message.contains("panicked")),
            "the boundary answers INTERNAL_ERROR: {:?}",
            turn.answers[0]
        );

        // The next turn is healthy, and the publish diff the panicked read
        // deferred still drains.
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the deferred publish diff drains on recovery: {:?}",
            turn.publishes
        );
        assert!(
            turn.publishes[0].diagnostics.is_empty(),
            "the deferred push is the post-write base view: {:?}",
            turn.publishes[0]
        );
        assert!(
            turn.answers[0].1.is_ok(),
            "the session survives the panic: {:?}",
            turn.answers[0]
        );
    }

    /// A panicking answer worker (the `join` degrade, #1834): the panic
    /// escapes the per-answer guard, so the dead worker's claimed job
    /// answers its own internal-error row while every other request still
    /// answers `Ok` — the old `join().expect` propagated the panic and the
    /// group boundary errored the whole group instead — and the session
    /// serves the next request.
    #[test]
    fn a_panicking_answer_worker_yields_error_rows_and_the_session_serves_the_next_request() {
        let (_workspace, mut session) = fixture("answer-worker-join-unit");
        session.sweep().expect("sweep");
        let _ = session.service();

        // Eight compact requests share one read group, so the group's
        // fan-out engages the worker threads (one job per request). The
        // armed trigger fires in a spawned worker between the job receive
        // and its contained answer: that job's request is the error row.
        // The armed group's fan-out leaves the queue to the spawned workers
        // (the probe module's contract), which pins this shape: the serving
        // thread cannot drain the queue before the workers start, so the
        // armed job always reaches a spawned worker — exactly one dies on
        // its first claimed job.
        let ids: Vec<i64> = (2..10).collect();
        answer_worker_panic_probe::arm();
        for &id in &ids {
            session.queue_command(
                RequestId::Num(id),
                Request::Analyze {
                    targets: Vec::new(),
                    format: None,
                    verbosity: Verbosity::Compact,
                    agent: None,
                    context: None,
                    serve_early: false,
                },
            );
        }
        let turn = session.service();
        answer_worker_panic_probe::disarm();
        assert_eq!(
            turn.answers.len(),
            ids.len(),
            "every request answers exactly once: {:?}",
            turn.answers
        );
        let answered_ids: Vec<&RequestId> = turn.answers.iter().map(|(id, _)| id).collect();
        for id in &ids {
            assert!(
                answered_ids.contains(&&RequestId::Num(*id)),
                "request id {id} is lost: {answered_ids:?}"
            );
        }
        let mut ok_answers = 0usize;
        let mut error_answers = 0usize;
        for (id, answer) in &turn.answers {
            match answer {
                Ok(_) => ok_answers += 1,
                Err(SessionError::Internal(message)) if message.contains("panicked") => {
                    error_answers += 1;
                }
                Err(other) => panic!("request {id:?} answers an unexpected error: {other:?}"),
            }
        }
        assert_eq!(
            ok_answers,
            ids.len() - 1,
            "the unclaimed jobs still answer Ok (the old code errored the whole group)"
        );
        assert_eq!(
            error_answers, 1,
            "the dead worker's claimed job yields exactly its error row"
        );

        // The session is alive: the next request answers normally.
        session.queue_command(
            RequestId::Num(20),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.answers[0].1.is_ok(),
            "the session serves the next request: {:?}",
            turn.answers[0]
        );
    }

    /// The contained-panic publish fallback (#1310): a base analysis that
    /// panics on the write's turn schedules ONE self-driven retry, and the
    /// deferred diff drains on it
    /// with no further client input — a contained panic degrades into a
    /// bounded recovery, never a silent publishless hang. The retry drain
    /// is a normal drain: the publish diff is pure, so the file's
    /// post-write set goes out on the first healthy analysis.
    #[test]
    fn a_contained_base_panic_publishes_through_the_scheduled_retry() {
        let (workspace, mut session) = fixture("panic-retry-publish-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // The cold-start shape: one batch stages the edit and the
        // publish-carrying read, the base analysis panics at the
        // containment boundary, and the client sends nothing further.
        sync_text(&mut session, &main, CLEAN_MAIN);
        crate::probe::arm_read_panic();
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "the panicked turn planned no publishes: {:?}",
            turn.publishes
        );
        assert!(
            session.publish_retry_deadline().is_some(),
            "the containment scheduled the one-shot fallback retry"
        );

        // Not due yet: the loop-top call is a no-op before the instant.
        assert!(
            session.retry_deferred_publish(Instant::now()).is_none(),
            "the fallback never fires before its deadline"
        );

        // No intake at all: past the scheduled instant the fallback turn
        // fires (the main loop's deadline-bounded receive wakes for it) and
        // the deferred diff drains.
        let later = Instant::now() + PUBLISH_RETRY_DELAY + Duration::from_millis(50);
        let turn = session
            .retry_deferred_publish(later)
            .expect("the deferred retry fires past its deadline");
        assert_eq!(
            turn.publishes.len(),
            1,
            "the deferred diff drained without client input: {:?}",
            turn.publishes
        );
        assert!(
            turn.publishes[0].diagnostics.is_empty(),
            "the push is the post-write base view: {:?}",
            turn.publishes[0]
        );
        assert!(
            session.publish_retry_deadline().is_none(),
            "one-shot: nothing stays scheduled after the retry drained"
        );
    }

    /// The fallback is bounded (#1310): a retry whose analysis is contained
    /// again schedules nothing further and stops the ladder until the next
    /// applied write changes the content — one degrade line per cycle, no
    /// self-driven re-analysis churn on a persistently panicking corpus.
    #[test]
    fn a_second_contained_panic_stops_the_retry_ladder_until_content_changes() {
        let (workspace, mut session) = fixture("panic-retry-bounded-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // First containment: the one-shot retry is scheduled.
        sync_text(&mut session, &main, CLEAN_MAIN);
        crate::probe::arm_read_panic();
        let _ = session.service();
        assert!(session.publish_retry_deadline().is_some());

        // The retry's own analysis is contained too: the degrade engages
        // (one stderr line marks it) and no second self-driven retry is
        // scheduled — the diff stays deferred to the next intake.
        crate::probe::arm_read_panic();
        let later = Instant::now() + PUBLISH_RETRY_DELAY + Duration::from_millis(50);
        let turn = session
            .retry_deferred_publish(later)
            .expect("the retry fires");
        assert!(
            turn.publishes.is_empty(),
            "the retry was contained as well: {:?}",
            turn.publishes
        );
        assert!(
            session.publish_retry_deadline().is_none(),
            "bounded: a contained retry schedules nothing further"
        );

        // Further intake on the SAME content is contained too — the stopped
        // ladder stays stopped: no retry is scheduled while blocked.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        crate::probe::arm_read_panic();
        let turn = session.service();
        assert!(
            matches!(&turn.answers[0].1, Err(SessionError::Internal(message))
                if message.contains("panicked")),
            "the containment still answers internal error: {:?}",
            turn.answers[0]
        );
        assert!(
            session.publish_retry_deadline().is_none(),
            "the stopped ladder stays stopped while the content is unchanged"
        );

        // The next applied write changes the content and lifts the stop:
        // the clean drain publishes the deferred diff, and a fresh
        // containment on the new content schedules a fresh one-shot retry.
        sync_text(&mut session, &main, "var lifted = 3;\n");
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the deferred diff drains on the content-changing intake: {:?}",
            turn.publishes
        );
        sync_text(&mut session, &main, "var rearm = 4;\n");
        crate::probe::arm_read_panic();
        let _ = session.service();
        assert!(
            session.publish_retry_deadline().is_some(),
            "the lifted ladder engages afresh for the new content"
        );
    }

    /// A synced file that never publishes (every drain contained, the
    /// retry ladder stopped blocked) still pushes once when a later write
    /// changes the content: the applied write lifts the ladder's stop and
    /// the next drain's diff carries the file's fresh rows — the client
    /// is never left with a permanently unpublished file.
    #[test]
    fn a_never_published_file_publishes_on_the_next_applied_write() {
        let (workspace, mut session) = fixture_with("close-force-publish-unit", CLEAN_MAIN);
        let main = workspace.path("lib/main.dart");
        let uri = crate::uri::from_path(&main);

        session.sweep().expect("sweep");
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "a clean workspace publishes nothing: {:?}",
            turn.publishes
        );

        // Broken content syncs in; the base group panics at the
        // containment boundary before any publish plan, and the scheduled
        // retry is contained too — the ladder stops blocked with the file
        // still unpublished.
        sync_text(&mut session, &main, BROKEN_MAIN);
        crate::probe::arm_read_panic();
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "the panicked turn planned no publishes: {:?}",
            turn.publishes
        );
        assert!(
            session.publish_retry_deadline().is_some(),
            "the containment scheduled the one-shot fallback retry"
        );
        crate::probe::arm_read_panic();
        let later = Instant::now() + PUBLISH_RETRY_DELAY + Duration::from_millis(50);
        let turn = session
            .retry_deferred_publish(later)
            .expect("the retry fires");
        assert!(
            turn.publishes.is_empty(),
            "the retry was contained as well: {:?}",
            turn.publishes
        );
        assert!(
            session.publish_retry_deadline().is_none(),
            "the ladder stops blocked"
        );

        // A fresh applied write lifts the stop: the clean drain publishes
        // the deferred diff — the file's rows arrive on that turn.
        sync_text(&mut session, &main, CLEAN_MAIN);
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the content-changing intake drains the deferred diff: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].uri, uri);
        assert!(
            turn.publishes[0].diagnostics.is_empty(),
            "the push is the clean base state: {:?}",
            turn.publishes[0]
        );
    }

    /// A staged file that never existed on disk: the removal half of sync
    /// intake drops it again. The set's own publish went out once, the
    /// removal's clearing push once, and the baseline drops with the
    /// removal so later drains stay quiet.
    #[test]
    fn a_synced_then_removed_file_publishes_and_clears_once() {
        let (workspace, mut session) = fixture_with("overlay-only-close-unit", CLEAN_MAIN);
        let only = workspace.path("lib/only.dart");

        session.sweep().expect("sweep");
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "a clean workspace publishes nothing: {:?}",
            turn.publishes
        );

        // The staged set interns the never-on-disk file and the drain
        // publishes its row.
        sync_text(&mut session, &only, BROKEN_MAIN);
        let turn = session.service();
        assert_eq!(turn.publishes.len(), 1, "{:?}", turn.publishes);
        assert_eq!(turn.publishes[0].diagnostics.len(), 1);

        // The removal: the closing drain clears it exactly once.
        session.stage(OverlayChange::Remove { path: only });
        session.ensure_write();
        session.ensure_read(session.default_context, Tier::Normal);
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "one clearing push for the removed file: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].diagnostics, [] as [wire::Diagnostic; 0]);
        assert!(session.staged.is_empty());

        // The baseline dropped with the removal: later drains stay quiet.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "the removed file never republishes: {:?}",
            turn.publishes
        );
    }

    /// One batch — two staged sets then a removal for the same path, no
    /// intervening drain: staging merges last-wins per path, so the
    /// removal displaces both texts and the applied state equals absent
    /// (the earlier payloads never surface). The clearing push still rides
    /// the diff (the baseline held the seeded error).
    #[test]
    fn a_single_batch_set_set_remove_merges_last_wins() {
        let (workspace, mut session) = fixture("batch-open-edit-close-unit");
        let main_path = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let turn = session.service();
        assert_eq!(turn.publishes.len(), 1, "the seeded error published");

        session.stage(OverlayChange::Set {
            path: main_path.clone(),
            bytes: b"var a = 1;\n".to_vec(),
        });
        session.stage(OverlayChange::Set {
            path: main_path.clone(),
            bytes: b"var b = 2;\n".to_vec(),
        });
        session.stage(OverlayChange::Remove {
            path: main_path.clone(),
        });
        session.ensure_write();
        session.ensure_read(session.default_context, Tier::Normal);
        let turn = session.service();

        assert_eq!(
            turn.publishes.len(),
            1,
            "the removal's clearing push: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].diagnostics, [] as [wire::Diagnostic; 0]);
        assert!(session.staged.is_empty(), "the merged set applied");
        let engine = session.engine(session.default_context);
        let main_file = engine
            .file_table()
            .try_file_id(main_path.as_path())
            .expect("the swept file is resident");
        assert!(
            engine.content(main_file).is_none(),
            "the removal won the last-wins merge — the file left the view"
        );
    }

    /// Containment is per group (#690): a panicking base group answers its
    /// own requests `INTERNAL_ERROR` while the turn's agent group still
    /// analyzes and answers — one group's panic no longer poisons the rest
    /// of the turn.
    #[test]
    fn a_panicking_base_group_leaves_the_agent_group_answering() {
        let (workspace, mut session) = fixture("panic-groups-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();
        session
            .set_overlay(
                "A",
                vec![(main, StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()))],
            )
            .expect("stage A");
        let (id_a, a) = check_request(2, &[workspace.path("lib")], Some("A"), None);
        session.queue_command(id_a, a);
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        // Groups sort base first, so the armed trigger fires on the base
        // group; the agent group runs after it in the same turn.
        crate::probe::arm_read_panic();
        let turn = session.service();

        let by_id = |wanted: i64| {
            &turn
                .answers
                .iter()
                .find(|(id, _)| *id == RequestId::Num(wanted))
                .expect("answer present")
                .1
        };
        assert!(
            matches!(by_id(3), Err(SessionError::Internal(message)) if message.contains("panicked")),
            "the panicking base group answers INTERNAL_ERROR: {:?}",
            by_id(3)
        );
        assert!(
            by_id(2).is_ok(),
            "the agent group still answered in the same turn: {:?}",
            by_id(2)
        );

        // And the session carries on.
        session.queue_command(
            RequestId::Num(4),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.answers[0].1.is_ok(),
            "the session survives: {:?}",
            turn.answers[0]
        );
    }

    /// A panic in a LATER group (an agent view) leaves the same turn's
    /// publish diff intact: the base group sorts first and drains the
    /// write's diff before the agent group ever runs (#690).
    #[test]
    fn an_agent_group_panic_keeps_the_turns_publish_diff() {
        let (workspace, mut session) = fixture("panic-publish-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();
        session
            .set_overlay(
                "A",
                vec![(
                    main.clone(),
                    StagedFile::Bytes(AGENT_B_MAIN.as_bytes().to_vec()),
                )],
            )
            .expect("stage A");
        let (id_a, a) = check_request(2, &[workspace.path("lib")], Some("A"), None);
        session.queue_command(id_a, a);
        sync_text(&mut session, &main, CLEAN_MAIN);
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        // The agent group is the turn's second (base sorts first): the
        // armed trigger skips past the base group and fires there.
        crate::probe::arm_read_panic_on_group(1);
        let turn = session.service();

        assert_eq!(
            turn.publishes.len(),
            1,
            "the write's diff drained in the same turn: {:?}",
            turn.publishes
        );
        assert!(
            turn.publishes[0].diagnostics.is_empty(),
            "the push is the base view, never the agent's rows: {:?}",
            turn.publishes[0]
        );
        let by_id = |wanted: i64| {
            &turn
                .answers
                .iter()
                .find(|(id, _)| *id == RequestId::Num(wanted))
                .expect("answer present")
                .1
        };
        assert!(
            by_id(3).is_ok(),
            "the base group answered before the panic: {:?}",
            by_id(3)
        );
        assert!(
            matches!(by_id(2), Err(SessionError::Internal(message)) if message.contains("panicked")),
            "the panicking agent group answers INTERNAL_ERROR: {:?}",
            by_id(2)
        );
    }

    /// The write path's containment: a panicking apply does not lose the
    /// client's staged edits — they are restaged (last-wins) and the next
    /// real intake's write task applies them. Re-enqueueing immediately
    /// would retry the same panicked apply every drain, so the restage
    /// deliberately waits for new intake instead.
    #[test]
    fn a_panicking_write_restages_the_edits_for_the_next_apply() {
        let (workspace, mut session) = fixture("write-panic-unit");
        let main_path = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // The apply panics; the engine keeps its old view and the edits come
        // back staged.
        sync_text(&mut session, &main_path, "var client = 1;\n");
        crate::probe::arm_write_panic();
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "the write did not land, so nothing changed: {:?}",
            turn.publishes
        );
        assert!(
            !session.staged.is_empty(),
            "the edits are restaged, not dropped"
        );
        let main_file = session
            .engine(session.default_context)
            .file_table()
            .try_file_id(main_path.as_path())
            .expect("the swept file is resident");
        assert_eq!(
            session
                .engine(session.default_context)
                .content(main_file)
                .expect("resident content"),
            BROKEN_MAIN.as_bytes(),
            "the panicked apply did not land"
        );

        // The next real intake applies the restaged edit alongside the new
        // one — the client's first word is not lost.
        let second = workspace.path("lib/second.dart");
        sync_text(&mut session, &second, "var second = 2;\n");
        let turn = session.service();
        assert!(
            !turn.publishes.is_empty(),
            "the reconciled push drains: {:?}",
            turn.publishes
        );
        let engine = session.engine(session.default_context);
        let main_file = engine
            .file_table()
            .try_file_id(main_path.as_path())
            .expect("the swept file is resident");
        assert_eq!(
            engine.content(main_file).expect("resident content"),
            "var client = 1;\n".as_bytes(),
            "the restaged edit applied with the next write task"
        );
        let second_file = engine
            .file_table()
            .try_file_id(workspace.path("lib/second.dart").as_path())
            .expect("the synced file is interned by its apply");
        assert_eq!(
            engine.content(second_file).expect("synced content"),
            "var second = 2;\n".as_bytes()
        );
    }

    /// The retry heals the write-panic residue too (#1364's pair): the
    /// apply containment re-stages the edits without a write task, and a
    /// second contained turn strands them with the old retry deadline —
    /// the retry alone must re-arm the write, apply the residue, and
    /// publish the post-edit view, with no further client
    /// input. (The test above recovers through a NEW edit; this one
    /// recovers through the retry, the quiet-client shape.)
    #[test]
    fn the_publish_retry_reapplies_the_staged_residue_after_a_panicking_write() {
        let (workspace, mut session) = fixture("write-panic-retry-unit");
        let main_path = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // Turn one: the edit applies, the publish-carrying read panics —
        // the one-shot retry is scheduled.
        sync_text(&mut session, &main_path, CLEAN_MAIN);
        crate::probe::arm_read_panic();
        let _ = session.service();
        assert!(session.publish_retry_deadline().is_some());

        // Turn two: a second edit stages, its apply panics (the edits
        // re-stage with no write task), and the read panics again — the
        // old deadline is kept and the residue is stranded.
        sync_text(&mut session, &main_path, "var recovered = 7;\n");
        crate::probe::arm_write_panic();
        crate::probe::arm_read_panic();
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "both tasks contained: {:?}",
            turn.publishes
        );
        assert!(!session.staged.is_empty(), "the residue is stranded");
        assert!(session.write.is_none(), "no write task survives the panic");

        // Quiet client: past the deadline the retry alone re-arms the
        // write, drains the residue, and publishes the post-edit state.
        let later = Instant::now() + PUBLISH_RETRY_DELAY + Duration::from_millis(50);
        let turn = session
            .retry_deferred_publish(later)
            .expect("the retry fires");
        assert_eq!(
            turn.publishes.len(),
            1,
            "the retry drains the deferred diff: {:?}",
            turn.publishes
        );
        assert!(
            turn.publishes[0].diagnostics.is_empty(),
            "the push carries the post-edit content: {:?}",
            turn.publishes[0]
        );
        assert!(session.staged.is_empty(), "the residue drained");
        let engine = session.engine(session.default_context);
        let main_file = engine
            .file_table()
            .try_file_id(main_path.as_path())
            .expect("the swept file is resident");
        assert_eq!(
            engine.content(main_file).expect("resident content"),
            "var recovered = 7;\n".as_bytes(),
            "the retry applied the stranded edit"
        );
        assert!(
            session.publish_retry_deadline().is_none(),
            "the retry drained; nothing stays scheduled"
        );
    }

    /// The retained-baseline marker is code+source, not code alone: a
    /// plugin emitting the crash code under its own source keeps its rows
    /// (its baseline must stabilize); only the engine's own row is one-shot.
    #[test]
    fn crash_row_marker_matches_code_and_source() {
        let engine_row = wire::Diagnostic {
            range: wire::Range {
                start: wire::Position {
                    line: 0,
                    character: 0,
                },
                end: wire::Position {
                    line: 0,
                    character: 0,
                },
            },
            severity: 1,
            code: dartq_diagnostics::DARTQ_PLUGIN_CRASHED.name.to_owned(),
            source: "dartq".into(),
            message: "plugin `echo` crashed".into(),
        };
        assert!(Session::is_engine_crash_row(&engine_row));

        let colliding = wire::Diagnostic {
            source: "echo".into(),
            ..engine_row.clone()
        };
        assert!(
            !Session::is_engine_crash_row(&colliding),
            "a plugin's own code collision is not a one-shot row"
        );

        let ordinary = wire::Diagnostic {
            code: "uri_does_not_exist".into(),
            ..engine_row
        };
        assert!(!Session::is_engine_crash_row(&ordinary));
    }

    /// The shared overlay store is swept at the turn boundary (daemon-audit
    /// finding 2): N distinct edit states leave the store bounded, and
    /// analysis answers stay correct after the sweeps.
    #[test]
    fn overlay_store_sweep_bounds_the_shared_store() {
        let (workspace, mut session) = fixture("overlay-gc-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();
        for version in 0..(GC_CONTENTS_THRESHOLD * 2) {
            sync_text(
                &mut session,
                &main,
                &format!("void main() {{}} // v{version}\n"),
            );
            let _ = session.service();
        }
        let contents = session.overlay_store_contents();
        assert!(
            contents <= GC_CONTENTS_THRESHOLD + 4,
            "the turn-boundary sweep bounds the store: {contents} contents after {} edits",
            GC_CONTENTS_THRESHOLD * 2
        );

        // The sweeps never corrupted the analysis state.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(turn.answers[0].1.is_ok());
    }

    /// The same bound under agent-overlay churn (the store-hygiene ticket's
    /// shape): distinct agent overlays driven through turns cross the
    /// threshold — each wear/restore cycle leaves the agent's content dead
    /// in the shared store — the turn-boundary sweep evicts it, and a
    /// still-active agent's next turn answers correctly after the sweeps.
    #[test]
    fn agent_overlay_churn_is_swept_at_the_turn_boundary() {
        let (workspace, mut session) = fixture("agent-overlay-gc-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();

        // One distinct content per agent: N agents accumulate N garbage
        // contents across their turns.
        let count = GC_CONTENTS_THRESHOLD + 8;
        for index in 0..count {
            let agent = format!("agent-{index}");
            session
                .set_overlay(
                    &agent,
                    vec![(
                        main.clone(),
                        StagedFile::Bytes(format!("void agent() {{}} // {index}\n").into_bytes()),
                    )],
                )
                .expect("under the agent cap");
            session.queue_command(
                RequestId::Num(i64::try_from(index).expect("index fits i64") + 2),
                Request::Analyze {
                    targets: Vec::new(),
                    format: None,
                    verbosity: Verbosity::Compact,
                    agent: Some(agent),
                    context: None,
                    serve_early: false,
                },
            );
            let turn = session.service();
            assert!(
                turn.answers[0].1.is_ok(),
                "agent {index} answers: {:?}",
                turn.answers[0]
            );
        }
        let contents = session.overlay_store_contents();
        assert!(
            contents <= GC_CONTENTS_THRESHOLD + 4,
            "the turn-boundary sweep bounds the store: {contents} contents after {count} \
             agent overlays"
        );

        // A still-active agent's next turn is correct after the sweeps: the
        // view materializes again from its staged overlay.
        session.queue_command(
            RequestId::Num(10_000),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: Some(format!("agent-{}", count - 1)),
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.answers[0].1.is_ok(),
            "the still-active agent answers after the sweeps: {:?}",
            turn.answers[0]
        );
    }

    /// The byte watermark (#947 F7): a few large documents sweep the store
    /// even though the entry count never nears the count threshold — 64
    /// entries of huge states was the unbounded-residency shape. The tally
    /// resets only on a sweep, so zero after the last drain means the byte
    /// rule fired (the count threshold could not have: 6 contents < 64).
    #[test]
    fn byte_watermark_sweeps_the_store_below_the_count_threshold() {
        let (workspace, mut session) = fixture("gc-byte-watermark-unit");
        session.set_gc_byte_limit(256);
        session.sweep().expect("sweep");
        let _ = session.service();

        let main = workspace.path("lib/main.dart");
        for version in 0..6u64 {
            let text = format!("void main() {{}} // v{version} {}", "x".repeat(280));
            sync_text(&mut session, &main, &text);
            let _ = session.service();
        }
        assert_eq!(
            session.gc_bytes_since_sweep(),
            0,
            "the byte watermark swept at the turn boundary"
        );
        assert!(
            session.overlay_store_contents() <= 4,
            "the byte-driven sweep keeps the store at its live set"
        );

        // The sweeps never corrupted the analysis state.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(turn.answers[0].1.is_ok());
    }

    /// The delta table's cap eviction (#947 F8): past the cap the lowest
    /// cursors drop — the rows only a client paging from a very old `since`
    /// could still ask about (the contract sends them to a re-sync) — and
    /// the newest paths survive untouched.
    #[test]
    fn delta_table_evicts_oldest_cursors_past_the_cap() {
        let (_workspace, mut session) = fixture("delta-cap-unit");
        session.set_delta_path_cap(8);

        for index in 0..12u64 {
            let path = PathBuf::from(format!("/w/lib/file_{index}.dart"));
            session.changed.insert(path, index + 1);
        }
        session.evict_delta_paths();

        assert_eq!(session.changed.len(), 7, "the cap's newest 7/8 stay");
        for index in 0..5u64 {
            assert!(
                !session
                    .changed
                    .contains_key(&PathBuf::from(format!("/w/lib/file_{index}.dart"))),
                "cursor {} (the oldest) evicted",
                index + 1
            );
        }
        for index in 5..12u64 {
            assert!(
                session
                    .changed
                    .contains_key(&PathBuf::from(format!("/w/lib/file_{index}.dart"))),
                "cursor {} (recent) kept",
                index + 1
            );
        }
    }

    /// The session live-path ceiling (#1887), admission arm: a legit small
    /// batch admits whole, the intake answers `Ok`, the engine's
    /// interned-path count grows by exactly the batch's new paths at the
    /// drain, and no ceiling trip ever records.
    ///
    /// The baseline is the first drain's settled count: a fresh fixture's
    /// first analysis interns its own derived paths (the missing import's
    /// resolved target, the mounted `pubspec.yaml`, the synthetic
    /// `<dart:…>` faces), so measuring from the sweep alone would fold
    /// that growth into the batch's delta.
    #[test]
    fn live_path_ceiling_admits_a_legit_small_batch() {
        let (workspace, mut session) = fixture("live-path-admits");
        assert_eq!(
            session.live_path_cap, SESSION_MAX_LIVE_PATHS,
            "the adjudicated constant is the standing bound"
        );
        session.sweep().expect("sweep");
        let _ = session.service();
        let live_before = session.engine(session.default_context).file_table().len();

        let extra = workspace.path("lib/extra.dart");
        std::fs::write(&extra, CLEAN_MAIN).expect("write extra");
        session
            .queue_disk_changes(std::slice::from_ref(&extra))
            .expect("a legit batch admits under the ceiling");
        let turn = session.service();
        assert!(
            turn.answers.iter().all(|(_, answer)| answer.is_ok()),
            "nothing degrades under the ceiling"
        );

        let live_after = session.engine(session.default_context).file_table().len();
        assert_eq!(live_after, live_before + 1, "one new path interned");
        assert!(!session.ceiling_reported, "no trip, no degrade row");
    }

    /// The session live-path ceiling (#1887), refusal arm: a batch that
    /// would push the interned count past the cap answers the structured
    /// `INVALID_PARAMS` error naming the ceiling and stages nothing; the
    /// one `ResidencyDegradeLog` row records exactly once per session and
    /// surfaces as a `ResidencyDegrade` trace row at the next non-empty
    /// apply.
    #[test]
    fn live_path_ceiling_rejects_an_over_ceiling_batch_once() {
        let (workspace, mut session) = fixture("live-path-refuses");
        let trace_path = workspace.path("trace.jsonl");
        session
            .engine_mut(session.default_context)
            .set_trace_sink(Some(
                dartq_engine::event::TraceSink::create(&trace_path).expect("sink opens"),
            ));

        // A legit first sync lands (the drain interns it), so the ceiling
        // arithmetic runs over a real interned count.
        let main = workspace.path("lib/main.dart");
        std::fs::write(&main, CLEAN_MAIN).expect("write main");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("the first sync admits");
        let _ = session.service();
        let live = session.engine(session.default_context).file_table().len();
        assert!(live > 0, "the drained sync interned its path");

        // A batch of two new paths past a cap of `live + 1` trips: the
        // whole batch is refused, nothing stages.
        session.set_live_path_cap(live + 1);
        let batch: Vec<PathBuf> = (0..2)
            .map(|index| {
                let path = workspace.path(&format!("lib/churn_{index}.dart"));
                std::fs::write(&path, CLEAN_MAIN).expect("write churn file");
                path
            })
            .collect();
        let error = session
            .queue_disk_changes(&batch)
            .expect_err("the over-ceiling batch is refused");
        let SessionError::InvalidParams(message) = &error else {
            panic!("the structured error is InvalidParams: {error:?}");
        };
        assert!(
            message.contains("session live-path ceiling exceeded")
                && message.contains(&format!("past the {}-path session ceiling", live + 1)),
            "the error names the ceiling: {message}"
        );
        assert!(session.staged.is_empty(), "a refusal stages nothing");
        let anchored = session.engine(session.default_context).file_table().len();
        assert_eq!(
            anchored,
            live + 1,
            "the degrade row's anchor is an id only — the batch stays refused"
        );

        // The row drains once, at the next non-empty apply, as a
        // ResidencyDegrade trace row naming the ceiling.
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("a legit re-sync admits");
        let _ = session.service();
        let traced = std::fs::read_to_string(&trace_path).expect("the sink wrote its tail");
        assert_eq!(
            traced
                .lines()
                .filter(|line| line.contains("\"event\":\"ResidencyDegrade\""))
                .count(),
            1,
            "exactly one ceiling row: {traced}"
        );
        assert!(
            traced.contains("\"face\":\"session live-path ceiling\""),
            "the row names the ceiling: {traced}"
        );

        // A second trip answers the error again but records no second row.
        let error = session
            .queue_disk_changes(&batch)
            .expect_err("the over-ceiling batch is refused again");
        assert!(matches!(error, SessionError::InvalidParams(_)));
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("a legit re-sync admits");
        let _ = session.service();
        let traced = std::fs::read_to_string(&trace_path).expect("the sink wrote its tail");
        assert_eq!(
            traced
                .lines()
                .filter(|line| line.contains("\"event\":\"ResidencyDegrade\""))
                .count(),
            1,
            "the ceiling row stays one per session: {traced}"
        );
    }

    /// The live-agent cap: one more overlay than the cap answers
    /// `INVALID_PARAMS` until one is cleared.
    #[test]
    fn agent_overlay_count_is_capped() {
        let (workspace, mut session) = fixture("agent-cap-unit");
        let main = workspace.path("lib/main.dart");

        for index in 0..MAX_AGENTS {
            session
                .set_overlay(
                    &format!("agent-{index}"),
                    vec![(
                        main.clone(),
                        StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()),
                    )],
                )
                .expect("under the cap");
        }
        assert!(
            session
                .set_overlay(
                    "overflow",
                    vec![(
                        main.clone(),
                        StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec())
                    )]
                )
                .is_err(),
            "the cap rejects a new agent"
        );
        session.clear_overlay("agent-0");
        session
            .set_overlay(
                "overflow",
                vec![(main, StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()))],
            )
            .expect("a cleared slot frees room");
    }

    /// The per-agent file ceiling (#947 F3): merging past
    /// `MAX_OVERLAY_FILES` files is rejected atomically — nothing stages,
    /// and an overwrite that keeps the count at the cap still fits.
    #[test]
    fn agent_overlay_file_count_is_capped() {
        let (workspace, mut session) = fixture("agent-files-cap-unit");
        let files: Vec<(PathBuf, StagedFile)> = (0..MAX_OVERLAY_FILES)
            .map(|index| {
                (
                    workspace.path(&format!("lib/f{index}.dart")),
                    StagedFile::Bytes(b"var x = 1;\n".to_vec()),
                )
            })
            .collect();
        session
            .set_overlay("A", files)
            .expect("the cap fits exactly");

        // One more file rejects; the staged set is untouched.
        let error = session
            .set_overlay(
                "A",
                vec![(
                    workspace.path("lib/extra.dart"),
                    StagedFile::Bytes(b"var y = 2;\n".to_vec()),
                )],
            )
            .expect_err("the cap rejects growth");
        assert!(
            matches!(error, SessionError::InvalidParams(ref message) if message.contains("file cap")),
            "{error}"
        );
        assert_eq!(
            session.agents["A"].files.len(),
            MAX_OVERLAY_FILES,
            "the rejection staged nothing"
        );

        // Overwriting an already-staged path does not grow the count.
        session
            .set_overlay(
                "A",
                vec![(
                    workspace.path("lib/f0.dart"),
                    StagedFile::Bytes(b"var z = 3;\n".to_vec()),
                )],
            )
            .expect("an overwrite stays at the cap");
        assert_eq!(session.agents["A"].files.len(), MAX_OVERLAY_FILES);
    }

    /// The per-agent byte ceiling (#947 F3): staged bytes past
    /// `MAX_OVERLAY_BYTES` are rejected `INVALID_PARAMS`; exactly the cap
    /// fits.
    #[test]
    fn agent_overlay_bytes_are_capped() {
        let (workspace, mut session) = fixture("agent-bytes-cap-unit");
        let full = vec![0u8; MAX_OVERLAY_BYTES];
        session
            .set_overlay(
                "A",
                vec![(workspace.path("lib/big.dart"), StagedFile::Bytes(full))],
            )
            .expect("exactly the byte cap fits");

        let error = session
            .set_overlay(
                "A",
                vec![(
                    workspace.path("lib/one.dart"),
                    StagedFile::Bytes(b"x".to_vec()),
                )],
            )
            .expect_err("one byte past the cap rejects");
        assert!(
            matches!(error, SessionError::InvalidParams(ref message) if message.contains("byte cap")),
            "{error}"
        );
        // The rejection is atomic: only the first file staged.
        assert_eq!(session.agents["A"].files.len(), 1);
    }

    /// The session-wide staged-total ceiling (#962 P3-2): every agent may
    /// hold its own per-agent cap, but the sum across agents is capped —
    /// one byte past `MAX_OVERLAY_TOTAL_BYTES` rejects atomically for the
    /// staging agent, and clearing an agent frees budget again.
    #[test]
    fn session_overlay_total_is_capped() {
        let (workspace, mut session) = fixture("session-total-cap-unit");
        let agents_at_cap = MAX_OVERLAY_TOTAL_BYTES / MAX_OVERLAY_BYTES;
        for index in 0..agents_at_cap {
            let agent = format!("A{index}");
            let full = vec![0u8; MAX_OVERLAY_BYTES];
            session
                .set_overlay(
                    &agent,
                    vec![(workspace.path("lib/big.dart"), StagedFile::Bytes(full))],
                )
                .expect("each agent holds its own cap within the session total");
        }

        // One byte past the session total rejects the staging agent only.
        let error = session
            .set_overlay(
                "E",
                vec![(
                    workspace.path("lib/one.dart"),
                    StagedFile::Bytes(b"x".to_vec()),
                )],
            )
            .expect_err("the session total rejects growth");
        assert!(
            matches!(error, SessionError::InvalidParams(ref message) if message.contains("total cap")),
            "{error}"
        );
        assert!(
            !session.agents.contains_key("E"),
            "the rejection staged nothing"
        );
        assert_eq!(session.agents.len(), agents_at_cap);

        // Clearing an agent frees its budget for the next stager.
        session.clear_overlay("A0");
        session
            .set_overlay(
                "E",
                vec![(
                    workspace.path("lib/one.dart"),
                    StagedFile::Bytes(b"x".to_vec()),
                )],
            )
            .expect("a cleared agent frees session budget");
    }

    // -----------------------------------------------------------------------
    // Write-face path confinement (#947 F4): overlay staging + commit are
    // the only RPC faces that put bytes on disk, so their paths must stay
    // inside the workspace root. The read faces keep CLI parity.
    // -----------------------------------------------------------------------

    /// Staging rejects any path whose normalized form escapes the workspace
    /// root — absolute or relative — and normalizes in-root detours.
    #[test]
    fn overlay_staging_rejects_paths_outside_the_workspace() {
        let (workspace, mut session) = fixture("overlay-confine-unit");
        let main = workspace.path("lib/main.dart");

        // Absolute escape.
        let error = session
            .set_overlay(
                "A",
                vec![(
                    PathBuf::from("/etc/dartq-escape"),
                    StagedFile::Bytes(b"x".to_vec()),
                )],
            )
            .expect_err("an absolute path outside the root rejects");
        assert!(
            matches!(error, SessionError::InvalidParams(ref message) if message.contains("escapes")),
            "{error}"
        );
        // Relative `..` escape.
        let outside = session.set_overlay(
            "A",
            vec![(
                workspace.path("../../outside.dart"),
                StagedFile::Bytes(b"x".to_vec()),
            )],
        );
        assert!(
            matches!(outside, Err(SessionError::InvalidParams(ref message)) if message.contains("escapes")),
            "{outside:?}"
        );
        // Nothing staged by either rejection — the agent table stayed empty.
        assert!(!session.has_agent("A"), "a rejected set stages nothing");

        // An in-root `..` detour normalizes and stages under its real path.
        session
            .set_overlay(
                "A",
                vec![(
                    workspace.path("lib/../lib/main.dart"),
                    StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()),
                )],
            )
            .expect("an in-root detour stages");
        assert_eq!(session.agents["A"].files.len(), 1);
        assert!(
            session.agents["A"].files.contains_key(&main),
            "the staged path normalized: {:?}",
            session.agents["A"].files.keys().collect::<Vec<_>>()
        );
    }

    /// The commit-time canonical check (#947 F4, belt and braces): a symlink
    /// planted in the worktree between staging and commit must not aim the
    /// write outside the root, even though staging's lexical pass saw it
    /// inside. The refusal leaves the staged view intact and writes nothing.
    #[cfg(unix)]
    #[test]
    fn overlay_commit_rejects_a_symlink_escape() {
        let (workspace, mut session) = fixture("commit-symlink-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        // A directory outside the workspace, reachable through an in-root
        // symlink.
        let outside = std::env::temp_dir().join(format!(
            "dartq-commit-escape-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        fs::create_dir_all(&outside).expect("outside dir");
        let link = workspace.path("link");
        std::os::unix::fs::symlink(&outside, &link).expect("symlink");

        session
            .set_overlay(
                "A",
                vec![(
                    link.join("x.dart"),
                    StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()),
                )],
            )
            .expect("staging is lexical: the symlink is not followed yet");

        let error = session
            .commit_overlay("A")
            .expect_err("the canonical check rejects the escape");
        assert!(
            matches!(error, SessionError::InvalidParams(ref message) if message.contains("escapes")),
            "{error}"
        );
        assert!(
            !outside.join("x.dart").exists(),
            "nothing was written outside the root"
        );
        assert_eq!(
            session.agents["A"].files.len(),
            1,
            "the staged view stays intact on refusal"
        );
        let _ = fs::remove_dir_all(&outside);
    }

    // -----------------------------------------------------------------------
    // Multi-root contexts, overlay commit,
    // warm start (#482's daemon wiring)
    // -----------------------------------------------------------------------

    /// The conditional-import fixture: the default context (no declared
    /// variables) resolves `heavy.dart`; the forked context (declaring
    /// `dart.library.heavy`) resolves `light.dart` — one workspace, two
    /// observable views.
    const COND_MAIN: &str =
        "import 'heavy.dart' if (dart.library.heavy) 'light.dart';\nvoid main() { heavy(); }\n";
    /// `heavy.dart`: broken at the URI layer, so the heavy branch's rows
    /// are recognizable in any view.
    const HEAVY_DART: &str = "import 'missing.dart';\nvoid heavy() {}\n";
    /// `light.dart`: clean.
    const LIGHT_DART: &str = "void light() {}\n";

    /// A throwaway snapshot store rooted at `root` (the caller keeps the
    /// path to count generations).
    fn store_at(root: PathBuf) -> SnapshotStore {
        SnapshotStore::open(SnapshotConfig {
            root: Some(root),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root")
    }

    /// The `t` context's config over the shared pool: same workspace and
    /// SDK identity as the default, forked by the declared variable. The
    /// SDK reloads per config (the snapshot type is not `Clone`).
    fn fork_config(
        workspace: &Workspace,
        pool: &dartq_engine::ContentPool,
    ) -> (String, EngineConfig) {
        let mut fork = workspace.engine_config();
        fork.store = dartq_engine::pooled_memory_store(pool);
        fork.declared_variables
            .insert("dart.library.heavy".to_owned(), "true".to_owned());
        ("t".to_owned(), fork)
    }

    /// Writes the mapping-threshold fixture into `lib/pooled.dart`: a valid
    /// Dart file of at least [`dartq_source::MMAP_MIN_BYTES`] bytes — the
    /// size class discovery loads as a mapping (`open_source`; smaller
    /// files read into exact-size owned buffers, the per-file page-rounding
    /// and VM-region costs of tiny mappings being several times their
    /// text) — and returns its byte length.
    fn write_mapped_fixture(workspace: &Workspace) -> u64 {
        let text = format!(
            "void pooled() {{}}\n// {}\n",
            "x".repeat(dartq_source::MMAP_MIN_BYTES as usize)
        );
        fs::write(workspace.path("lib/pooled.dart"), &text).expect("write pooled");
        text.len() as u64
    }

    /// The conditional fixture's workspace: `main` plus the two branch
    /// files on disk.
    fn cond_workspace() -> Workspace {
        let workspace = Workspace::new(COND_MAIN);
        fs::write(workspace.path("lib/heavy.dart"), HEAVY_DART).expect("write heavy");
        fs::write(workspace.path("lib/light.dart"), LIGHT_DART).expect("write light");
        workspace
    }

    /// A two-context session over the conditional fixture — the tagless
    /// default plus `t` — with every caller-built store wired to one heap
    /// content pool (#483's multi-context construction contract; assembly's
    /// default posture rebinds them to the shared mapped pool). Returns the
    /// pool (the caller-built #483 shape) and the store root (to count
    /// generations).
    fn fixture_two_contexts(
        name: &str,
    ) -> (Workspace, Session, dartq_engine::ContentPool, PathBuf) {
        let workspace = cond_workspace();
        let pool = dartq_engine::ContentPool::new();
        let mut base = workspace.engine_config();
        base.store = dartq_engine::pooled_memory_store(&pool);
        let root = store_root(name);
        let session = Session::with_contexts(
            base,
            [fork_config(&workspace, &pool)],
            Some(store_at(root.clone())),
            None,
        )
        .expect("session");
        (workspace, session, pool, root)
    }

    /// Requests route by `context` tag: the default context resolves the
    /// conditional import's heavy branch, the declared-variable fork
    /// resolves light — each answer comes from its own engine, over one
    /// shared content pool.
    #[test]
    fn requests_route_to_their_declared_context() {
        let (_workspace, mut session, _pool, _root) = fixture_two_contexts("route-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        // The session's shared mapped pool holds the workspace's three
        // distinct contents exactly once — not once per context (the #483
        // sharing contract, observed through the daemon face; assembly
        // rebinds the fixture's caller-built heap pool to the mapped one).
        let corpus_bytes = (COND_MAIN.len() + HEAVY_DART.len() + LIGHT_DART.len()) as u64;
        assert_eq!(
            session.shared_store_bytes(),
            Some(corpus_bytes),
            "three files shared across both engines"
        );

        // The forked tag exists; a typo would fail loud at the wire.
        assert!(session.has_context("t"));
        assert!(!session.has_context("nope"));

        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: Some("t".into()),
                serve_early: false,
            },
        );
        let turn = session.service();
        assert_eq!(turn.answers.len(), 2, "one answer per request");
        assert!(turn.answers[0].1.is_ok(), "the default view answers");
        assert!(turn.answers[1].1.is_ok(), "the forked view answers");
        // The tag routed to its own context — a distinct engine from the
        // default, forked by the declared variable (the ContextKey fold).
        // The fork's observable analysis divergence (the conditional import
        // resolving the light branch) is the engine's declared-variables
        // wiring, not the daemon's routing — pinned there, not here.
        assert_ne!(
            session.route(Some("t")),
            session.default_context,
            "the tag names its own context"
        );
    }

    /// A forked context's read carries no publish duty (#1364 gap): with
    /// the publish diff due (the write applied, the default read contained)
    /// a forked-only turn answers from its own engine, publishes nothing,
    /// and leaves the diff due for the retry's default-context drain. A
    /// context-blind gate would clear the diff without planning its
    /// publishes, silently dropping it.
    #[test]
    fn a_forked_read_leaves_the_due_publish_diff_to_the_default_context() {
        let (workspace, mut session, _pool, _root) = fixture_two_contexts("fork-publish-duty-unit");
        let main = workspace.path("lib/main.dart");
        let uri = crate::uri::from_path(&main);

        session.sweep().expect("sweep");
        let _ = session.service();

        // The edit applies; the default read's base group panics — the
        // diff is due and the one-shot retry owns it. The content carries
        // exactly one row (`uri_does_not_exist`): the retry's push asserts
        // the row count below.
        sync_text(
            &mut session,
            &main,
            "import 'missing.dart';\nvoid main() {}\n",
        );
        crate::probe::arm_read_panic();
        let _ = session.service();
        assert!(session.publish_retry_deadline().is_some());

        // A forked request drains before the retry: it answers, publishes
        // nothing, and consumes nothing.
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: Some("t".into()),
                serve_early: false,
            },
        );
        let turn = session.service();
        assert_eq!(turn.answers.len(), 1, "{:?}", turn.answers);
        assert!(turn.answers[0].1.is_ok(), "the forked view answers");
        assert!(
            turn.publishes.is_empty(),
            "the forked turn publishes nothing: {:?}",
            turn.publishes
        );
        assert!(session.publishes_due, "the forked read left the diff due");

        // The retry drains it on the default context.
        let later = Instant::now() + PUBLISH_RETRY_DELAY + Duration::from_millis(50);
        let turn = session
            .retry_deferred_publish(later)
            .expect("the retry fires");
        assert_eq!(
            turn.publishes.len(),
            1,
            "the deferred diff drained: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].uri, uri);
        assert_eq!(turn.publishes[0].diagnostics.len(), 1);
    }

    /// Equal configurations dedup to one context: tags over the
    /// default's config shape share its engine, and the flush writes ONE
    /// generation (equal salt) — the forked pair's two generations are the
    /// contrast pinned by the warm-start test below.
    #[test]
    fn equal_config_tags_share_one_context_and_generation() {
        let workspace = cond_workspace();
        let pool = dartq_engine::ContentPool::new();
        let mut base = workspace.engine_config();
        base.store = dartq_engine::pooled_memory_store(&pool);
        let mut a = workspace.engine_config();
        a.store = dartq_engine::pooled_memory_store(&pool);
        let mut b = workspace.engine_config();
        b.store = dartq_engine::pooled_memory_store(&pool);
        let root = store_root("dedup-unit");
        let mut session = Session::with_contexts(
            base,
            [("a".to_owned(), a), ("b".to_owned(), b)],
            Some(store_at(root.clone())),
            None,
        )
        .expect("session");

        session.sweep().expect("sweep");
        let _ = session.service();

        // Both tags route — through the one shared engine — and answer.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: Some("a".into()),
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.answers[0].1.is_ok(),
            "the shared tag answers: {:?}",
            turn.answers
        );

        // The sink dirties on an overlay apply only.
        sync_text(&mut session, &workspace.path("lib/main.dart"), COND_MAIN);
        let _ = session.service();
        session.flush_snapshot();
        let generations = fs::read_dir(root.join("snapshots"))
            .expect("the flush wrote the generations dir")
            .count();
        assert_eq!(
            generations, 1,
            "equal configurations share one generation directory"
        );
    }

    /// The warm-start wiring (#482 consumed by the daemon): the flush
    /// writes one generation per DISTINCT context configuration — forked
    /// contexts' salts never collide on a directory — and a fresh session
    /// over the same store warm-starts (load + ingest before the first
    /// apply) and answers the same views.
    #[test]
    fn flush_writes_per_context_generations_and_warm_start_replays() {
        let (workspace, mut session, _pool, root) = fixture_two_contexts("warm-unit");
        session.sweep().expect("sweep");
        let _ = session.service();
        // The sink dirties on an overlay apply only: a base write marks the
        // flush due (the sweep's discovery alone never saves).
        sync_text(&mut session, &workspace.path("lib/main.dart"), COND_MAIN);
        let _ = session.service();
        session.flush_snapshot();
        let generations = fs::read_dir(root.join("snapshots"))
            .expect("the flush wrote the generations dir")
            .count();
        assert_eq!(
            generations, 2,
            "one generation per distinct configuration: the fork's salt separates the directories"
        );

        // A fresh daemon world: same store, same workspace, same declared
        // contexts — its contexts warm-start at construction.
        let pool = dartq_engine::ContentPool::new();
        let mut base = workspace.engine_config();
        base.store = dartq_engine::pooled_memory_store(&pool);
        let mut warm = Session::with_contexts(
            base,
            [fork_config(&workspace, &pool)],
            Some(store_at(root)),
            None,
        )
        .expect("warm session");
        warm.sweep().expect("sweep");
        let _ = warm.service();
        warm.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        warm.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: Some("t".into()),
                serve_early: false,
            },
        );
        let turn = warm.service();
        assert_eq!(turn.answers.len(), 2);
        assert!(
            turn.answers[0].1.is_ok() && turn.answers[1].1.is_ok(),
            "the warm session answers both views: {:?}",
            turn.answers
        );
        // The fresh session's contexts stayed distinct through the load.
        assert_ne!(warm.route(Some("t")), warm.default_context);
    }

    /// The default [`SessionRuntime`] is the standing posture (#1088's
    /// flag floor): the 2048 MiB budget, no trace sink, no L3 content
    /// store, the shared mapped store on (#1842).
    #[test]
    fn session_runtime_default_keeps_the_standing_posture() {
        let runtime = SessionRuntime::default();
        assert_eq!(runtime.memory_limit_mib, DEFAULT_MEMORY_LIMIT_MIB);
        assert!(runtime.trace.is_none(), "untraced by default");
        assert!(
            runtime.content_store_limit.is_none(),
            "the L3 cap stays unarmed by default"
        );
        assert!(runtime.pooled_mapped_store, "the shared pool is default-on");
    }

    /// The content-store cap arms the L3 store on the default
    /// context and every declared extra (`content_store` is the engine's
    /// observability face); the standing posture leaves it unarmed.
    #[test]
    fn runtime_content_store_cap_arms_every_context() {
        let workspace = cond_workspace();
        let pool = dartq_engine::ContentPool::new();
        let mut base = workspace.engine_config();
        base.store = dartq_engine::pooled_memory_store(&pool);
        let session = Session::with_runtime(
            base,
            [fork_config(&workspace, &pool)],
            Some(store_at(store_root("runtime-store-cap"))),
            None,
            SessionRuntime {
                content_store_limit: Some(64 * 1024 * 1024),
                ..SessionRuntime::default()
            },
        )
        .expect("session");
        assert!(
            session
                .engine(session.default_context)
                .content_store()
                .is_some(),
            "the cap arms the default context's store"
        );
        let extra = session.route(Some("t"));
        assert!(
            session.engine(extra).content_store().is_some(),
            "the cap arms every declared context's store"
        );

        let (_, plain) = fixture("runtime-store-unarmed");
        assert!(
            plain
                .engine(plain.default_context)
                .content_store()
                .is_none(),
            "the standing posture keeps the store unarmed"
        );
    }

    /// The pooled-mapped posture: `SessionRuntime
    /// ::pooled_mapped_store` rebinds every context's content store to one
    /// shared [`dartq_engine::MappedContentPool`] at assembly — the Arc
    /// content-identity contract holds (both contexts' engines resolve the
    /// same contents through the pool, so the pool holds each once), and
    /// both contexts still route and answer. The residency posture follows
    /// `open_source`'s size split: the small fixture files land as
    /// exact-size owned read copies (a mapping of a few-KiB source rounds
    /// up to whole pages and costs a VM region — several times its text),
    /// while a file at [`dartq_source::MMAP_MIN_BYTES`] stays a mapping —
    /// the mapped share of the pool, shared across contexts by the same
    /// refcounted slot.
    #[test]
    fn pooled_mapped_store_posture_shares_mapped_content_across_contexts() {
        let workspace = cond_workspace();
        let mapped_bytes = write_mapped_fixture(&workspace);
        let mut fork = workspace.engine_config();
        fork.declared_variables
            .insert("dart.library.heavy".to_owned(), "true".to_owned());
        let session = Session::with_runtime(
            workspace.engine_config(),
            [("t".to_owned(), fork)],
            Some(store_at(store_root("pooled-mapped"))),
            None,
            SessionRuntime {
                pooled_mapped_store: true,
                ..SessionRuntime::default()
            },
        )
        .expect("session");

        // Probes armed: the pool exists and starts empty.
        assert_eq!(session.shared_store_bytes(), Some(0));
        assert_eq!(session.shared_store_mapped_bytes(), Some(0));

        let mut session = session;
        session.sweep().expect("sweep");
        let _ = session.service();

        // Cross-context dedup: the workspace's distinct contents land once
        // in the pool — the same identity contract `pool.len() == N` pins
        // on the memory pool — observed through the deduplicated byte face
        // (both contexts loaded the same files).
        let corpus_bytes = [COND_MAIN, HEAVY_DART, LIGHT_DART]
            .iter()
            .map(|text| text.len() as u64)
            .sum::<u64>()
            + mapped_bytes;
        assert_eq!(
            session.shared_store_bytes(),
            Some(corpus_bytes),
            "each distinct content is pooled once across both contexts"
        );
        assert_eq!(
            session.shared_store_mapped_bytes(),
            Some(mapped_bytes),
            "small files hold as owned read copies — the threshold file is \
             the pool's whole mapped share"
        );
        // Routing is unaffected by the posture: the forked tag answers.
        // The fork's own apply runs here — its pending discovery drains on
        // its first analysis (contexts apply lazily per view).
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: Some("t".into()),
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(turn.answers[0].1.is_ok(), "the forked view answers");
        assert!(session.has_context("t"));

        // Both contexts now hold the same mapped corpus through the shared
        // pool — the identity is the shared slot, not a per-context copy,
        // and the pool still counts each content once.
        let extra = session.route(Some("t"));
        assert_eq!(
            session.engine(extra).stored_mapped_bytes(),
            session
                .engine(session.default_context)
                .stored_mapped_bytes(),
            "both contexts hold the same mapped corpus by refcount"
        );
        assert_eq!(
            session.shared_store_bytes(),
            Some(corpus_bytes),
            "the second context's load deduped against the pool — no growth"
        );

        // Overlay writes land as owned slots — bytes, not mappings — while
        // the mapped corpus stays put (the amortized store GC retires the
        // stale mapping far past this test's edit).
        sync_text(&mut session, &workspace.path("lib/main.dart"), CLEAN_MAIN);
        let _ = session.service();
        assert_eq!(
            session.shared_store_mapped_bytes(),
            Some(mapped_bytes),
            "the mapped corpus is untouched by the overlay write"
        );
        assert_eq!(
            session.shared_store_bytes(),
            Some(corpus_bytes + CLEAN_MAIN.len() as u64),
            "the new content pools once — owned bytes beside the mapped slots"
        );
    }

    /// The default posture is the shared mapped pool (#1842): the default
    /// [`SessionRuntime`] flips the flag on, a default-constructed session
    /// assembles the pool at the seam (the probes report the armed face,
    /// not `None`), and a minimal real-path run loads the workspace's file
    /// text into the pool on the first drain — the store actually engaged.
    /// The residency posture follows `open_source`'s size split: small
    /// files hold as exact-size owned read copies, a file at
    /// [`dartq_source::MMAP_MIN_BYTES`] holds as a mapping. The explicit
    /// opt-out (`pooled_mapped_store: false`) keeps the caller-built
    /// stores untouched: no pool, probes `None` — the A/B posture for the
    /// store decomposition comparison.
    #[test]
    fn pooled_mapped_store_defaults_on_engages_the_shared_pool() {
        assert!(SessionRuntime::default().pooled_mapped_store);

        // The default runtime: the pool exists from assembly (armed, empty)
        // and the workspace's file text lands in the pool on the first
        // drain.
        let workspace = cond_workspace();
        let mapped_bytes = write_mapped_fixture(&workspace);
        let mut session = Session::with_runtime(
            workspace.engine_config(),
            Vec::new(),
            Some(store_at(store_root("pooled-mapped-default"))),
            None,
            SessionRuntime::default(),
        )
        .expect("session");
        assert_eq!(
            session.shared_store_bytes(),
            Some(0),
            "the pool is assembled with the default runtime"
        );
        session.sweep().expect("sweep");
        let _ = session.service();
        let corpus_bytes =
            (COND_MAIN.len() + HEAVY_DART.len() + LIGHT_DART.len()) as u64 + mapped_bytes;
        assert_eq!(
            session.shared_store_bytes(),
            Some(corpus_bytes),
            "the minimal run engages the pool — the workspace text pooled once"
        );
        assert_eq!(
            session.shared_store_mapped_bytes(),
            Some(mapped_bytes),
            "small files hold as owned read copies — the threshold file is \
             the pool's whole mapped share"
        );

        // The explicit opt-out restores the caller-built stores: no pool,
        // the probes' honest not-armed answer.
        let workspace = cond_workspace();
        let session = Session::with_runtime(
            workspace.engine_config(),
            Vec::new(),
            Some(store_at(store_root("pooled-mapped-optout"))),
            None,
            SessionRuntime {
                pooled_mapped_store: false,
                ..SessionRuntime::default()
            },
        )
        .expect("session");
        assert_eq!(session.shared_store_bytes(), None);
        assert_eq!(session.shared_store_mapped_bytes(), None);
    }

    /// The memory budget rides [`SessionRuntime`] into the default
    /// context's engine and the sink receives its events: a 0-MiB
    /// budget deterministically degrades at the first boundary poll (any
    /// real RSS exceeds it) and the sink's JSONL carries the
    /// `MemoryDegrade` line with the armed limit — the limit's and the
    /// sink's propagation pinned in one observable stroke.
    #[test]
    fn runtime_memory_limit_and_trace_sink_reach_the_engine() {
        let workspace = Workspace::new(CLEAN_MAIN);
        let trace_path = workspace.path("trace.jsonl");
        let mut session = Session::with_runtime(
            workspace.engine_config(),
            Vec::new(),
            Some(store_at(store_root("runtime-trace"))),
            None,
            SessionRuntime {
                memory_limit_mib: 0,
                trace: Some(
                    dartq_engine::event::TraceSink::create(&trace_path).expect("sink opens"),
                ),
                ..SessionRuntime::default()
            },
        )
        .expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();
        let traced = fs::read_to_string(&trace_path).expect("the sink wrote its tail");
        assert!(
            traced.contains("\"event\":\"MemoryDegrade\""),
            "the armed budget degrades at the first boundary poll: {traced}"
        );
        assert!(
            traced.contains("\"limit_mib\":0"),
            "the trace line carries the SessionRuntime limit: {traced}"
        );
    }

    /// The plugin weave (#471 phase B): a dead plugin is recorded at
    /// assembly; its crash row publishes on the FIRST analysis — anchored
    /// at the analyzed file when nothing has published yet (a sidecar that
    /// fails to start must never be silent on a clean workspace) — merged
    /// after the engine rows, and never repeats. The dead set is injected
    /// rather than reached through a manifest on disk: a
    /// missing-entrypoint manifest is *skipped* at discovery (never
    /// spawn-failed), and a spawnable one needs a real child process —
    /// both pinned by plugins.rs's own tests. This gate pins the session
    /// side of the weave.
    #[test]
    fn a_failing_plugin_surfaces_its_crash_row_on_the_base_publish() {
        let (_workspace, mut session) = fixture("plugin-crash-unit");
        // The broken plugin lands before the first drain: its spawn failure
        // surfaces on the first analysis itself.
        session.inject_plugins(PluginSet::with_dead_plugin(
            "dead",
            "restart budget of 3 exhausted",
        ));

        session.sweep().expect("sweep");
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "one push for the seeded file: {:?}",
            turn.publishes
        );
        let rows = &turn.publishes[0].diagnostics;
        assert_eq!(
            rows[0].code, "uri_does_not_exist",
            "engine rows stay first: {rows:?}"
        );
        assert_eq!(
            rows[1].code,
            dartq_diagnostics::DARTQ_PLUGIN_CRASHED.name,
            "the crash row publishes after the merge: {rows:?}"
        );
        assert_eq!(
            rows[1].source, "dartq",
            "crash rows ride the engine conversion"
        );

        // Once per session: the next base cycle is clean again (the crash
        // never baselined, the engine rows already published).
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "the crash row never repeats: {:?}",
            turn.publishes
        );
    }

    /// The one-shot answer face carries the plugin weave's rows: a queued
    /// `dartq/analyze` ask on the plugin-bearing base group renders the
    /// crash row beside the engine rows in its `diags` — the cold CLI
    /// face's merge contract, where the crash rides unfiltered by any
    /// covered rule (its anchor may name any analyzed file). The publish
    /// face keeps its own staging; this pins the answer face alone.
    #[test]
    fn a_failing_plugin_surfaces_its_crash_row_in_the_analyze_answer() {
        let (_workspace, mut session) = fixture("plugin-crash-answer");
        session.inject_plugins(PluginSet::with_dead_plugin(
            "dead",
            "restart budget of 3 exhausted",
        ));

        session.sweep().expect("sweep");
        session.queue_command(
            RequestId::Num(1),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let view = turn.answers[0]
            .1
            .as_ref()
            .expect("analyze answers")
            .as_value();
        let entries = view["diags"].as_array().expect("diagnostics array");
        let codes: Vec<&str> = entries
            .iter()
            .map(|row| row["code"].as_str().unwrap_or_default())
            .collect();
        assert!(
            codes.contains(&dartq_diagnostics::DARTQ_PLUGIN_CRASHED.name),
            "the crash row rides the answer beside the engine rows: {entries:?}"
        );
        assert!(
            codes.contains(&"uri_does_not_exist"),
            "the engine rows stay in the answer: {entries:?}"
        );

        // Once per session: the crash spent itself on the first cycle, so
        // the next ask's answer carries the engine rows alone.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let view = turn.answers[0]
            .1
            .as_ref()
            .expect("analyze answers")
            .as_value();
        let entries = view["diags"].as_array().expect("diagnostics array");
        let codes: Vec<&str> = entries
            .iter()
            .map(|row| row["code"].as_str().unwrap_or_default())
            .collect();
        assert!(
            !codes.contains(&dartq_diagnostics::DARTQ_PLUGIN_CRASHED.name),
            "the crash row never repeats in an answer: {entries:?}"
        );
    }

    /// The core-first publish order, observed end to end: the turn after
    /// the crash published carries an engine delta (a disk rewrite synced
    /// through the watch intake). The core plan stages the new engine rows;
    /// the plugin merge step adds nothing — the crash row spent itself on
    /// the first cycle, never baselined — so the rewrite publishes exactly
    /// the file's new engine rows, one push.
    #[test]
    fn the_plugin_merge_extends_the_core_push_instead_of_duplicating_it() {
        let (workspace, mut session) = fixture("core-first-unit");
        session.inject_plugins(PluginSet::with_dead_plugin(
            "dead",
            "restart budget of 3 exhausted",
        ));

        session.sweep().expect("sweep");
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the seeded error publishes with the crash appended: {:?}",
            turn.publishes
        );

        // The engine view changes on the next turn: the core plan's push
        // carries the new engine rows, and the spent crash row neither
        // repeats nor baselines into the rewrite.
        std::fs::write(workspace.path("lib/main.dart"), SYNTAX_BROKEN).expect("rewrite");
        session
            .queue_disk_changes(&[workspace.path("lib/main.dart")])
            .expect("sync admits");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "one push for the file — the merge extended the core plan's: {:?}",
            turn.publishes
        );
        let rows = &turn.publishes[0].diagnostics;
        // `void f() { x }` carries two oracle rows (the differential corpus
        // pins both: `expected_token` then `undefined_identifier`) and
        // nothing else — the crash row is once-per-session.
        assert_eq!(rows.len(), 2, "the rewritten file's engine rows only");
        assert_eq!(
            rows[0].code, "expected_token",
            "the new engine rows lead: {rows:?}"
        );
        assert_eq!(
            rows[1].code, "undefined_identifier",
            "the rewritten file's second engine row: {rows:?}"
        );

        // The next cycle is clean: engine rows baselined, crash spent.
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "no reconciliation churn after the merge: {:?}",
            turn.publishes
        );
    }

    /// The weave is contained a level finer than the group (#690): a panic
    /// in the plugin cycle skips that cycle's findings but the group's
    /// engine rows still answer and publish. The dead plugin's one-shot row
    /// was already spent on the first cycle (anchored at the analyzed
    /// file), the panic costs only its own cycle's rows, and the penalty
    /// over an already-dead set finds nothing live to disable — the session
    /// moves on with nothing further to report.
    #[test]
    fn a_panicking_plugin_cycle_keeps_the_group_alive_and_the_row_comes_once() {
        let (_workspace, mut session) = fixture("weave-panic-unit");
        session.inject_plugins(PluginSet::with_dead_plugin(
            "dead",
            "restart budget of 3 exhausted",
        ));

        session.sweep().expect("sweep");
        let turn = session.service();
        assert_eq!(turn.publishes.len(), 1, "one push: {:?}", turn.publishes);
        assert_eq!(
            turn.publishes[0]
                .diagnostics
                .last()
                .map(|row| row.code.as_str()),
            Some(dartq_diagnostics::DARTQ_PLUGIN_CRASHED.name),
            "the first cycle anchored the crash at the analyzed file: {:?}",
            turn.publishes[0].diagnostics
        );

        // The weave panics at the cycle's entry: no findings, no crash row
        // this cycle — but the group answers, so the engine rows flow.
        crate::probe::arm_weave_panic();
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.answers[0].1.is_ok(),
            "the group survived the weave panic: {:?}",
            turn.answers[0]
        );
        assert!(
            turn.publishes.is_empty(),
            "the panicking cycle skipped its rows: {:?}",
            turn.publishes
        );

        // The next cycle runs clean: the crash row was spent on the first
        // cycle and the panic held nothing back.
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            turn.publishes.is_empty(),
            "subsequent turns are clean: {:?}",
            turn.publishes
        );
    }

    /// The repeat-offender ladder (#690): panics on the plugin-bearing
    /// group count one per turn, the count never resets, and the third
    /// strike disables the plugin set (its disable transition is pinned by
    /// plugins.rs's own tests; this gate pins the ladder semantics).
    #[test]
    fn repeated_plugin_path_panics_climb_the_ladder_to_the_penalty() {
        let (_workspace, mut session) = fixture("panic-ladder-unit");
        session.inject_plugins(PluginSet::with_dead_plugin(
            "dead",
            "restart budget of 3 exhausted",
        ));

        session.sweep().expect("sweep");
        let _ = session.service();
        assert_eq!(session.plugin_path_panics, 0);

        for strike in 0..PLUGIN_PANIC_LIMIT {
            crate::probe::arm_read_panic();
            session.queue_command(
                RequestId::Num(i64::from(strike) + 2),
                Request::Analyze {
                    targets: Vec::new(),
                    format: None,
                    verbosity: Verbosity::Compact,
                    agent: None,
                    context: None,
                    serve_early: false,
                },
            );
            let turn = session.service();
            assert!(
                matches!(&turn.answers[0].1, Err(SessionError::Internal(_))),
                "strike {strike} answers INTERNAL_ERROR: {:?}",
                turn.answers[0]
            );
            assert_eq!(
                session.plugin_path_panics,
                strike + 1,
                "the ladder climbs one strike per turn"
            );
        }

        // The count never resets: a healthy cycle leaves it, a further
        // panic keeps climbing (saturating).
        session.queue_command(
            RequestId::Num(5),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let _ = session.service();
        assert_eq!(session.plugin_path_panics, PLUGIN_PANIC_LIMIT);
        crate::probe::arm_read_panic();
        session.queue_command(
            RequestId::Num(6),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let _ = session.service();
        assert_eq!(session.plugin_path_panics, PLUGIN_PANIC_LIMIT + 1);
    }

    /// `overlay.commit`: the agent's staged buffer
    /// writes back to the worktree, merges into the base view (the publish
    /// diff drains the clean set), and the staged entries free — the
    /// agent's view falls through to the committed base, whose change
    /// cursors moved at the commit drain.
    #[test]
    fn overlay_commit_writes_back_and_merges_the_base() {
        let (workspace, mut session) = fixture("commit-unit");
        let main = workspace.path("lib/main.dart");

        session.sweep().expect("sweep");
        let _ = session.service();
        session
            .set_overlay(
                "A",
                vec![(
                    main.clone(),
                    StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()),
                )],
            )
            .expect("stage");

        let before = session.cursor;
        assert_eq!(session.commit_overlay("A").expect("commit"), 1);
        assert_eq!(
            fs::read(&main).expect("read back"),
            CLEAN_MAIN.as_bytes(),
            "the buffer reached the worktree"
        );
        assert!(
            session.agents["A"].files.is_empty(),
            "the staged entries freed"
        );

        // The merge drains with the staged write: the base view publishes
        // clean, and the committed path's cursor moved at that drain.
        let turn = session.service();
        assert_eq!(
            turn.publishes.len(),
            1,
            "the merge's clear push: {:?}",
            turn.publishes
        );
        assert_eq!(turn.publishes[0].diagnostics, [] as [wire::Diagnostic; 0]);
        assert!(session.cursor > before, "the merge bumped the cursor");
        assert_eq!(
            session.changed.get(&main),
            Some(&session.cursor),
            "the committed path changed at the drain"
        );

        // The agent's view now falls through to the committed base.
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: Some("A".into()),
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            answer_codes(&turn.answers[0].1).is_empty(),
            "A sees the committed base: {:?}",
            turn.answers[0]
        );
    }

    /// Commit edges: an unknown agent is the usage tier; committing an
    /// already-merged agent (empty overlay) is a `0` no-op that stages
    /// nothing.
    #[test]
    fn overlay_commit_edges() {
        let (workspace, mut session) = fixture("commit-edges-unit");
        let main = workspace.path("lib/main.dart");

        assert!(
            matches!(
                session.commit_overlay("ghost"),
                Err(SessionError::InvalidParams(message)) if message.contains("ghost")
            ),
            "an unknown agent fails loud"
        );

        session.sweep().expect("sweep");
        let _ = session.service();
        session
            .set_overlay(
                "A",
                vec![(
                    main.clone(),
                    StagedFile::Bytes(CLEAN_MAIN.as_bytes().to_vec()),
                )],
            )
            .expect("stage");
        assert_eq!(session.commit_overlay("A").expect("first commit"), 1);
        let _ = session.service();
        // Second commit: the overlay emptied at the merge — a no-op.
        assert_eq!(session.commit_overlay("A").expect("second commit"), 0);
        assert!(session.staged.is_empty(), "the no-op staged nothing");
        assert_eq!(
            fs::read(&main).expect("disk"),
            CLEAN_MAIN.as_bytes(),
            "the disk state is untouched by the no-op"
        );
    }

    /// The `context` param's wire contract at the parse edge: the
    /// engine-view faces carry it; the disk-view faces reject it (the
    /// `agent_id` rule, extended).
    #[test]
    fn context_param_parses_on_engine_faces_and_rejects_on_disk_faces() {
        let request = crate::commands::parse(
            "dartq/check",
            &serde_json::json!({"paths": ["lib"], "context": "t"}),
            Path::new("/"),
        )
        .expect("check takes context");
        assert_eq!(request.context(), Some("t"));

        let error = crate::commands::parse(
            "dartq/fix",
            &serde_json::json!({"paths": ["lib"], "context": "t"}),
            Path::new("/"),
        )
        .expect_err("fix rejects context");
        assert!(error.contains("agent_id/context/since"), "{error}");

        let error = crate::commands::parse(
            "dartq/explain",
            &serde_json::json!({"symbol": "main", "context": "t"}),
            Path::new("/"),
        )
        .expect_err("explain rejects context");
        assert!(error.contains("agent_id/context"), "{error}");
    }

    /// The `role` param's wire contract at the parse edge: absent defaults
    /// to `primary`, the four exact spellings parse, and an alias is the
    /// usage tier naming the field.
    #[test]
    fn fix_role_param_defaults_to_primary_and_rejects_aliases() {
        let request = crate::commands::parse(
            "dartq/fix",
            &serde_json::json!({"paths": ["lib"]}),
            Path::new("/"),
        )
        .expect("absent role defaults");
        let crate::commands::Request::Fix { role, .. } = request else {
            panic!("the fix request");
        };
        assert_eq!(role, dartq_commands::fix::FixRole::Primary);

        for spelling in ["primary", "ignore_line", "ignore_file", "suppress"] {
            let request = crate::commands::parse(
                "dartq/fix",
                &serde_json::json!({"paths": ["lib"], "role": spelling}),
                Path::new("/"),
            )
            .unwrap_or_else(|error| panic!("`{spelling}` parses: {error}"));
            let crate::commands::Request::Fix { role, .. } = request else {
                panic!("the fix request");
            };
            assert_eq!(
                role,
                dartq_commands::fix::FixRole::parse(spelling).expect("spelling"),
                "`{spelling}`"
            );
        }

        // A bad spelling answers the shaped usage message — the parameter
        // named and the accepted spellings, so a consumer can self-correct
        // (both intakes share the shape: this parse and the live
        // `fix_stage` the MCP tool rides).
        let error = crate::commands::parse(
            "dartq/fix",
            &serde_json::json!({"paths": ["lib"], "role": "ignore"}),
            Path::new("/"),
        )
        .expect_err("aliases are the usage tier");
        assert_eq!(
            error,
            "invalid role `ignore`; expected one of primary, ignore_line, ignore_file, suppress",
            "the message names the parameter and the spellings"
        );

        // A non-string value takes the same shape without the spelling.
        let error = crate::commands::parse(
            "dartq/fix",
            &serde_json::json!({"paths": ["lib"], "role": 7}),
            Path::new("/"),
        )
        .expect_err("a non-string role is the usage tier too");
        assert_eq!(
            error,
            "invalid role; expected one of primary, ignore_line, ignore_file, suppress"
        );
    }

    /// dartq/analyze answers follow the CLI's severity-first printed order
    /// (severity, path bytes, offset, message — the analyze face's sort),
    /// not the engine's canonical (file, offset) order the other faces
    /// mirror: the fixture's file order (a.dart before b.dart) disagrees
    /// with severity-first, and the answer still puts b.dart's error first.
    #[test]
    fn analyze_answers_sort_severity_first_like_the_cli() {
        let workspace = Workspace::new(CLEAN_MAIN);
        // a.dart sorts first and carries only a static warning.
        fs::write(
            workspace.path("lib/a.dart"),
            "class C { void m() {} } void f(C c) { c?.m(); }\n",
        )
        .expect("write a.dart");
        // b.dart carries the URI-layer error.
        fs::write(
            workspace.path("lib/b.dart"),
            "import 'missing.dart';\nvoid main() {}\n",
        )
        .expect("write b.dart");
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("analyze-order-unit")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session =
            Session::with_store(workspace.engine_config(), store, None).expect("session");

        session.sweep().expect("sweep");
        let _ = session.service();
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let view = turn.answers[0]
            .1
            .as_ref()
            .expect("analyze answers")
            .as_value();
        let entries = view["diags"].as_array().expect("diagnostics array");
        assert_eq!(entries.len(), 2, "the warning plus the error: {entries:?}");
        assert_eq!(
            entries[0]["file"], "lib/b.dart",
            "the error sorts first despite b.dart sorting second (the CLI's severity-first order, the located spelling): {entries:?}"
        );
        assert_eq!(entries[0]["sev"], "error", "error first");
        assert_eq!(
            entries[1]["file"], "lib/a.dart",
            "the warning follows: {entries:?}"
        );
        assert_eq!(entries[1]["sev"], "warning", "warning second");
    }

    /// dartq/explain's `sdk` default is the session's resolved SDK root: a
    /// request without `sdk` still answers (the per-query engine assembles
    /// against the SDK the session itself runs on), and an explicit `sdk`
    /// stays authoritative — a bogus root is the usage tier.
    #[test]
    fn explain_sdk_defaults_to_the_session_root_and_explicit_wins() {
        let (workspace, mut session) = fixture("explain-sdk-unit");

        session.sweep().expect("sweep");
        let _ = session.service();

        // Absent `sdk`: the session's root backs the report.
        session.queue_command(
            RequestId::Num(2),
            Request::Explain {
                symbol: "main".into(),
                format: None,
                verbosity: Verbosity::Compact,
                since: None,
                sdk: None,
            },
        );
        let turn = session.service();
        let report = turn.answers[0]
            .1
            .as_ref()
            .expect("the session SDK backs the report")
            .as_value();
        assert_eq!(report["declaration"]["name"], "main");

        // Explicit `sdk` is authoritative: a bogus root fails loudly.
        session.queue_command(
            RequestId::Num(3),
            Request::Explain {
                symbol: "main".into(),
                format: None,
                verbosity: Verbosity::Compact,
                since: None,
                sdk: Some(workspace.path("no-such-sdk")),
            },
        );
        let turn = session.service();
        assert!(
            matches!(&turn.answers[0].1, Err(SessionError::InvalidParams(_))),
            "a bogus explicit sdk answers INVALID_PARAMS: {:?}",
            turn.answers[0]
        );
    }

    // -- The quit token (#2729) ---------------------------------------------

    /// A [`dartq_source::SourceStore`] that counts `get` calls and —
    /// once armed — flips a shared `AtomicBool` on the `flip_at`-th
    /// call: the deterministic mid-analysis quit for the token tests.
    /// The member fold's `Checkpoint` cadence then surfaces
    /// `Err(Cancelled)` inside the turn, exactly the way a serve-loop
    /// SIGTERM would flip the bound flag.
    struct FlipStore {
        inner: Box<dyn dartq_source::SourceStore + Send + Sync>,
        get_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        flip_at: Option<usize>,
        flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl dartq_source::SourceStore for FlipStore {
        fn put(&mut self, bytes: &[u8]) -> dartq_source::ContentId {
            self.inner.put(bytes)
        }
        fn get(&self, id: dartq_source::ContentId) -> Option<&[u8]> {
            let call = self
                .get_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            if self.flip_at == Some(call) {
                self.flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            self.inner.get(id)
        }
        fn remove(&mut self, id: dartq_source::ContentId) -> bool {
            self.inner.remove(id)
        }
        fn len(&self) -> usize {
            self.inner.len()
        }
        fn len_bytes(&self) -> u64 {
            self.inner.len_bytes()
        }
    }

    /// One part-library workspace (`lib/main.dart` plus `parts` part
    /// files): the multi-member fold a mid-analysis flip lands inside
    /// of. The unarmed session construction — the caller overrides
    /// `config.store` — returns the workspace and the engine config
    /// for that arming.
    fn part_library(parts: usize) -> (Workspace, dartq_engine::EngineConfig) {
        let mut main = String::from("library t;\n");
        for i in 0..parts {
            main.push_str(&format!("part 'p{i}.dart';\n"));
        }
        let workspace = Workspace::new(&main);
        for i in 0..parts {
            std::fs::write(
                workspace.path(&format!("lib/p{i}.dart")),
                format!("part of 'main.dart';\nint p{i}() => {i};\n"),
            )
            .expect("part file");
        }
        let config = workspace.engine_config();
        (workspace, config)
    }

    /// [`part_library`] assembled into a session: the counting store
    /// wraps `memory_store` so the test reads how many content reads
    /// the turn performed; `pooled_mapped_store` stays off so the
    /// armed store reaches the engine instead of being rebound.
    fn flip_session(
        name: &str,
        config: dartq_engine::EngineConfig,
        flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
        flip_at: Option<usize>,
    ) -> (Session, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let get_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut config = config;
        config.store = Box::new(FlipStore {
            inner: dartq_engine::memory_store(),
            get_calls: std::sync::Arc::clone(&get_calls),
            flip_at,
            flag: std::sync::Arc::clone(&flag),
        });
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root(name)),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session = Session::with_runtime(
            config,
            Vec::new(),
            Some(store),
            None,
            SessionRuntime {
                pooled_mapped_store: false,
                ..SessionRuntime::default()
            },
        )
        .expect("session");
        session.bind_quit_flag(flag);
        (session, get_calls)
    }

    /// #2729's core contract: a flip landing mid-analysis (the
    /// serve-loop's bound flag — signal hook or `cancel_analysis`)
    /// stops the turn's engine run at the next checkpoint — the
    /// requests answer `Cancelled` instead of waiting out the
    /// recompute — and the session still ends orderly: a no-request
    /// service drain and the shutdown tail (`flush_snapshot` /
    /// `shutdown_plugins`) run clean on the cancelled session. The
    /// unflipped baseline doubles as the output-neutral arm: a token
    /// nobody flips leaves the turn byte-identical.
    #[test]
    fn the_quit_flag_stops_a_mid_analysis_turn_and_the_session_ends_cleanly() {
        const PARTS: usize = 64;

        // The baseline: count the re-analyzing turn's content reads
        // and capture the honest answer set — the output-neutral arm.
        // The counter resets after the sweep drain so `flip_at`
        // calibrates against the dirty recompute alone (a quiet
        // re-analyze would answer fully cached and read nothing).
        let (workspace, config) = part_library(PARTS);
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut session, gets) = flip_session("quit-cancel-baseline", config, flag.clone(), None);
        session.sweep().expect("sweep");
        let _ = session.service();
        gets.store(0, std::sync::atomic::Ordering::Relaxed);
        // The dirty mark: a synced edit forces the read's recompute —
        // the member fold the flip lands inside.
        let main = workspace.path("lib/main.dart");
        let mut body = String::from("library t;\n");
        for i in 0..PARTS {
            body.push_str(&format!("part 'p{i}.dart';\n"));
        }
        body.push_str("int marker() => 0;\n");
        std::fs::write(&main, &body).expect("rewrite main");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let baseline_gets = gets.load(std::sync::atomic::Ordering::Relaxed);
        let baseline_answer = turn.answers[0]
            .1
            .as_ref()
            .expect("the unflipped turn answers the analysis")
            .as_value()
            .clone();
        assert!(
            baseline_gets > PARTS,
            "the baseline read enough contents for a mid-fold flip: {baseline_gets}"
        );
        assert!(!flag.load(std::sync::atomic::Ordering::Relaxed));
        drop(session);

        // The flipped run: `flip_at` 4 sets the quit cell inside the
        // turn's early engine work — the drain's fourth content read —
        // so the member fold's first `Checkpoint` stride already polls
        // the flipped flag and the analysis exits `Err(Cancelled)`
        // long before its baseline end. (A late flip can land in the
        // lint stage's reads, which poll no checkpoint.)
        let (workspace, config) = part_library(PARTS);
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut session, gets) =
            flip_session("quit-cancel-flipped", config, flag.clone(), Some(4));
        session.sweep().expect("sweep");
        let _ = session.service();
        gets.store(0, std::sync::atomic::Ordering::Relaxed);
        let main = workspace.path("lib/main.dart");
        std::fs::write(&main, &body).expect("rewrite main");
        session
            .queue_disk_changes(std::slice::from_ref(&main))
            .expect("sync admits");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        assert!(
            flag.load(std::sync::atomic::Ordering::Relaxed),
            "the armed store flipped the quit cell"
        );
        assert!(
            matches!(turn.answers[0].1, Err(SessionError::Cancelled)),
            "the in-flight turn answers cancelled: {:?}",
            turn.answers[0]
        );
        assert!(
            gets.load(std::sync::atomic::Ordering::Relaxed) < baseline_gets,
            "the cancelled run stopped early: {} reads vs {} baseline",
            gets.load(std::sync::atomic::Ordering::Relaxed),
            baseline_gets
        );
        // The baseline answer being a real document is the
        // output-neutral arm: the token adds its decrement-and-branch
        // per member and nothing else.
        assert!(baseline_answer["diags"].is_array());

        // The ladder-equivalent tail on the cancelled session: a quiet
        // drain returns at once (every later analysis cancels at its
        // first checkpoint) and the shutdown tail runs clean.
        let _ = session.service();
        session.flush_snapshot();
        session.shutdown_plugins();
        session.cancel_analysis();
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// The `dartq/memory` posture face end to end: the session's context
    /// arms the standing budget, the read pass polls the ladder at its
    /// boundaries, and the answer carries the posture — the armed limit,
    /// the no-pressure tier state, a real boundary sample (unix), and the
    /// warm counters — over the short-vocabulary object.
    #[test]
    fn the_memory_face_answers_the_armed_budget_posture() {
        let (_workspace, mut session) =
            fixture_with("memory-posture", "void main() => print('hi');\n");
        session.sweep().expect("sweep");
        let _ = session.service();
        session.queue_command(
            RequestId::Num(1),
            Request::Memory {
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
            },
        );
        let turn = session.service();
        let answer = turn.answers[0]
            .1
            .as_ref()
            .expect("the posture face answers")
            .as_value()
            .into_owned();
        assert_eq!(
            answer["limit_mib"].as_u64(),
            Some(DEFAULT_MEMORY_LIMIT_MIB),
            "the context's standing budget: {answer}"
        );
        assert_eq!(
            answer["degraded_tiers"].as_u64(),
            Some(0),
            "no pressure under the 2 GiB standing budget: {answer}"
        );
        assert!(
            answer["tier"].is_null(),
            "tier 0 carries no tier key: {answer}"
        );
        #[cfg(unix)]
        assert!(
            answer["rss"].as_u64().is_some(),
            "the read pass's boundary polls left a sample: {answer}"
        );
        assert!(
            answer["warm_done"].as_u64().is_some() && answer["warm_skipped"].as_u64().is_some(),
            "the warm counters ride beside the ladder state: {answer}"
        );
        assert_eq!(
            answer["v"].as_u64(),
            Some(u64::from(dartq_commands::SCHEMA_VERSION)),
            "the short-vocabulary stamp: {answer}"
        );
    }

    /// The answer cache's own rules (#4240), pure: canonical target sets
    /// share one entry, the LRU cap evicts least-recently-used, the byte
    /// cap refuses an answer that alone exceeds it, and accounting tracks
    /// every insert and eviction.
    #[test]
    fn the_answer_cache_holds_shapes_under_lru_and_byte_caps() {
        let (workspace, session) = fixture("answer-cache-rules");
        let context = session.default_context;
        let shape = |name: &str| {
            let mut spelled = vec![0];
            spelled.extend_from_slice(name.as_bytes());
            spelled.push(0);
            (context, spelled, crate::commands::RenderFormat::Json)
        };
        let entry = |bytes: usize| CachedAnswer {
            epoch: 7,
            wire: vec![b'x'; bytes].into(),
        };
        let mut cache = AnswerCache::default();
        cache.insert(shape("a"), entry(16));
        cache.insert(shape("b"), entry(16));
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.bytes_total, 32);
        // The LRU touch: `a` was just served, so filling to the cap evicts
        // `b` — the untouched least-recently-used leg — and leaves `a`.
        assert!(cache.get(&shape("a")).is_some());
        for index in 0..7 {
            cache.insert(shape(&format!("n{index}")), entry(16));
        }
        assert_eq!(cache.entries.len(), AnswerCache::CAP, "the entry cap holds");
        assert!(cache.get(&shape("b")).is_none(), "the LRU leg went");
        assert!(cache.get(&shape("a")).is_some(), "the touched leg stayed");
        // An answer over the byte cap alone never stores.
        cache.insert(shape("huge"), entry(AnswerCache::BYTES_CAP + 1));
        assert!(cache.get(&shape("huge")).is_none());
        // A clear drops everything, accounting included.
        cache.clear();
        assert!(cache.entries.is_empty() && cache.bytes_total == 0);
        fs::remove_dir_all(&workspace.root).ok();
    }

    /// The warm-turn answer cache (#4240): a quiet tree's repeated rendered
    /// analyze answers from the cache with byte-identical values and no
    /// engine turn (the conversion counter a full turn pays stays flat); an
    /// out-of-band disk edit the freshness walk picks up invalidates, and
    /// the full turn that follows re-renders the same bytes a from-scratch
    /// run produces (a comment append moves no diagnostic) and re-arms the
    /// cache. A staged write invalidates the same way.
    #[test]
    fn warm_analyze_turns_serve_cached_bytes_and_invalidate_on_edits() {
        let (workspace, mut session) = fixture("answer-cache");
        session.sweep().expect("sweep");
        let _ = session.service();
        let pull = |session: &mut Session, id: i64| {
            session.queue_command(
                RequestId::Num(id),
                Request::Analyze {
                    targets: Vec::new(),
                    format: Some(crate::commands::RenderFormat::Json),
                    verbosity: Verbosity::Compact,
                    agent: None,
                    context: None,
                    serve_early: false,
                },
            );
            crate::probe::reset_counters();
            let turn = session.service();
            let conversions = crate::probe::counters().0;
            (
                turn.answers[0]
                    .1
                    .as_ref()
                    .expect("the routed pull answers")
                    .as_value()
                    .into_owned(),
                conversions,
            )
        };

        // The first pull is cold for the cache: the full path runs (it
        // converts the broken import's rows) and stores the answer.
        let (first, conversions) = pull(&mut session, 1);
        assert!(conversions > 0, "the arming turn analyzed: {first}");
        assert_eq!(session.answers.entries.len(), 1, "the answer stored");
        let stored_epoch = session.answer_epoch;

        // The second pull over the same quiet tree serves from the cache:
        // identical value, zero conversions — no engine turn ran.
        let (second, conversions) = pull(&mut session, 2);
        assert_eq!(second, first, "the cached value is byte-equal");
        assert_eq!(conversions, 0, "a served turn analyzes nothing");
        assert_eq!(
            session.answer_epoch, stored_epoch,
            "a quiet turn bumps nothing"
        );

        // An out-of-band edit (a comment append — diagnostics stand, the
        // stamp moves): the freshness walk reloads it, the cache drops, and
        // the next pull runs the full path — converting again, re-rendering
        // the very same bytes (the comment moved no row), and re-arming.
        let main = workspace.path("lib/main.dart");
        let edited = format!(
            "{}// an out-of-band comment\n",
            fs::read_to_string(&main).expect("read main")
        );
        fs::write(&main, edited).expect("append the comment");
        let (third, conversions) = pull(&mut session, 3);
        assert!(conversions > 0, "an invalidated turn re-analyzes");
        assert_eq!(third, first, "the fresh bytes equal the frozen bytes");
        assert_eq!(session.answers.entries.len(), 1, "the full path re-armed");

        // The settled tree serves from the cache again.
        let (fourth, conversions) = pull(&mut session, 4);
        assert_eq!(fourth, first);
        assert_eq!(conversions, 0, "the re-armed cache serves");

        // A staged write invalidates the same way: the write applies ahead
        // of the read, the cache drops, and the answering turn analyzes.
        sync_text(
            &mut session,
            &main,
            "import 'also_missing.dart';\nvoid main() {}\n",
        );
        let (fifth, conversions) = pull(&mut session, 5);
        assert!(conversions > 0, "a landed write invalidates");
        assert_ne!(fifth, first, "the edited tree answers differently");
        let (sixth, conversions) = pull(&mut session, 6);
        assert_eq!(sixth, fifth, "the post-write answer re-caches");
        assert_eq!(conversions, 0);

        fs::remove_dir_all(&workspace.root).ok();
    }

    /// The warm-turn serve cost receipt (#4258): repeated rendered analyze
    /// turns over a quiet tree with a realistically heavy answer — per-turn
    /// wall time and the served payload's serialized bytes. The asserts pin
    /// structure (every turn serves byte-identical answers, turns after the
    /// first never analyze) and the medians print under `--nocapture` as the
    /// turn-time receipt; wall times are never asserted (machine noise).
    #[test]
    fn warm_turn_serve_cost_receipt() {
        // One undefined reference per statement: each names one diagnostic
        // row, so the rendered JSON answer carries real payload weight.
        let mut main = String::from("void main() {\n");
        for index in 0..4_000 {
            main.push_str(&format!(
                "  int v{index} = undefinedSymbolNumber{index} + {index};\n"
            ));
        }
        main.push_str("}\n");
        let (workspace, mut session) = fixture_with("answer-serve-receipt", &main);
        session.sweep().expect("sweep");
        let _ = session.service();
        let mut served: Vec<Vec<u8>> = Vec::new();
        let mut walls = Vec::new();
        for id in 1..=12i64 {
            session.queue_command(
                RequestId::Num(id),
                Request::Analyze {
                    targets: Vec::new(),
                    format: Some(crate::commands::RenderFormat::Json),
                    verbosity: Verbosity::Compact,
                    agent: None,
                    context: None,
                    serve_early: false,
                },
            );
            crate::probe::reset_counters();
            let start = std::time::Instant::now();
            let turn = session.service();
            walls.push(start.elapsed().as_secs_f64() * 1e3);
            let conversions = crate::probe::counters().0;
            let payload = turn.answers[0].1.as_ref().expect("the pull answers");
            served.push(payload.as_bytes().into_owned());
            if id > 1 {
                assert_eq!(conversions, 0, "turn {id} serves the cache: no analysis");
                assert!(
                    matches!(payload, AnswerPayload::Wire(_)),
                    "turn {id} serves the cached wire bytes"
                );
            }
        }
        for (index, bytes) in served.iter().enumerate() {
            assert_eq!(
                bytes,
                &served[0],
                "turn {} serves byte-identical answer bytes",
                index + 1
            );
        }
        let mut digest = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hasher::write(&mut digest, &served[0]);
        let digest = std::hash::Hasher::finish(&digest);
        let mut hits = walls[1..].to_vec();
        hits.sort_by(f64::total_cmp);
        println!(
            "serve receipt: {} bytes/turn, 12 turns (1 miss + 11 hits): miss {:.3} ms, hit median {:.3} ms, hit max {:.3} ms",
            served[0].len(),
            walls[0],
            hits[hits.len() / 2],
            hits[hits.len() - 1],
        );
        println!(
            "serve receipt: answer digest {digest:016x}, per-turn walls (ms): {}",
            walls
                .iter()
                .map(|ms| format!("{ms:.3}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert!(
            served[0].len() > 100_000,
            "the fixture answer is heavy enough to measure: {} bytes",
            served[0].len()
        );
        fs::remove_dir_all(&workspace.root).ok();
    }

    // ---- serve-early (#4268) ----

    /// The analyzed-view answer payload for one queued analyze request:
    /// the `as_value` view of whichever turn answered it. `format: None`
    /// takes the structured `diags` document — the row-level face the
    /// equivalence tests compare.
    fn analyze_answer(
        session: &mut Session,
        id: i64,
        targets: Vec<dartq_commands::analyze::Target>,
        serve_early: bool,
    ) -> serde_json::Value {
        analyze_answer_in(session, id, None, targets, serve_early)
    }

    /// [`analyze_answer`] with a context tag: the declared-context pins
    /// route their asks explicitly.
    fn analyze_answer_in(
        session: &mut Session,
        id: i64,
        context: Option<&str>,
        targets: Vec<dartq_commands::analyze::Target>,
        serve_early: bool,
    ) -> serde_json::Value {
        session.queue_command(
            RequestId::Num(id),
            Request::Analyze {
                targets,
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: context.map(str::to_owned),
                serve_early,
            },
        );
        let turn = session.service();
        turn.answers
            .iter()
            .find(|(rid, _)| *rid == RequestId::Num(id))
            .and_then(|(_, answer)| answer.as_ref().ok())
            .expect("the analyze request answers")
            .as_value()
            .into_owned()
    }

    /// The answer payload one serviced request produced — the value/wire
    /// distinction the cache pins read.
    fn answered_payload(turn: &Turn, id: i64) -> AnswerPayload {
        turn.answers
            .iter()
            .find(|(rid, _)| *rid == RequestId::Num(id))
            .and_then(|(_, answer)| answer.as_ref().ok())
            .expect("the request answers")
            .clone()
    }

    /// A `lib/a.dart` + `lib/b.dart` workspace: `a.dart` declares `Foo` and
    /// calls an undefined function (one engine row, always present), `b.dart`
    /// uses `Foo` cleanly.
    fn two_library_workspace(name: &str) -> Workspace {
        let workspace = Workspace::new(CLEAN_MAIN);
        fs::write(
            workspace.path("lib/a.dart"),
            "class Foo {\n  void meth() {}\n}\nvoid foo() {}\nvoid broken() { doesNotExist(); }\n",
        )
        .expect("write a.dart");
        fs::write(
            workspace.path("lib/b.dart"),
            "import 'a.dart';\nvoid main() {\n  Foo? f = Foo();\n  f.meth();\n  foo();\n}\n",
        )
        .expect("write b.dart");
        let _ = name;
        workspace
    }

    /// Opt-in on an unsettled context ⇒ the asked file's rows answer with
    /// the marker; the rows equal the settled run's rows for that file.
    #[test]
    fn serve_early_answers_the_asked_file_with_the_marker() {
        let workspace = two_library_workspace("serve-early-unit-on");
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("serve-early-unit-on")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session =
            Session::with_store(workspace.engine_config(), store, None).expect("session");

        // The startup walk + first drain settle the context — the settled
        // baseline for the same file.
        session.sweep().expect("sweep");
        let _ = session.service();
        assert!(
            session.settled.contains(&session.default_context),
            "the first full turn settles the context"
        );
        let a = workspace.path("lib/a.dart");
        let settled = analyze_answer(
            &mut session,
            1,
            vec![dartq_commands::analyze::Target::File(a.clone())],
            false,
        );
        assert!(settled.get("settle").is_none(), "settled answers unmarked");
        assert!(
            settled["diags"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "the fixture file carries a diagnostic: {settled}"
        );

        // Dirty the workspace: the write reopens the unsettled window, and
        // the serve-early ask rides the same drain's read.
        let b = workspace.path("lib/b.dart");
        fs::write(&b, "import 'a.dart';\nvoid main() {\n  Foo? f = Foo();\n  f.meth();\n  foo();\n  f.meth();\n}\n")
            .expect("rewrite b.dart");
        session
            .queue_disk_changes(&[b])
            .expect("disk changes queue");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: vec![dartq_commands::analyze::Target::File(a.clone())],
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: true,
            },
        );
        let turn = session.service();
        let early = turn
            .answers
            .iter()
            .find(|(rid, _)| *rid == RequestId::Num(2))
            .and_then(|(_, answer)| answer.as_ref().ok())
            .expect("the serve-early ask answers")
            .as_value()
            .into_owned();
        assert_eq!(
            early["settle"],
            serde_json::json!("may-precede-settle"),
            "the early answer carries the marker: {early}"
        );
        assert!(
            !session.settled.contains(&session.default_context),
            "the early turn never settles the context"
        );
        // The asked file's rows equal the settled run's rows.
        assert_eq!(
            early["diags"], settled["diags"],
            "the asked file's rows equal the settled run's"
        );
    }

    /// A settled context's serve-early ask degrades to the default face:
    /// same rows, no marker.
    #[test]
    fn serve_early_on_a_settled_context_degrades_unmarked() {
        let workspace = two_library_workspace("serve-early-unit-settled");
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("serve-early-unit-settled")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session =
            Session::with_store(workspace.engine_config(), store, None).expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();
        assert!(session.settled.contains(&session.default_context));

        let a = workspace.path("lib/a.dart");
        let answer = analyze_answer(
            &mut session,
            1,
            vec![dartq_commands::analyze::Target::File(a)],
            true,
        );
        assert!(
            answer.get("settle").is_none(),
            "a settled context's serve-early ask answers unmarked: {answer}"
        );
    }

    /// A mixed group (one serve-early ask, one plain ask) takes the full
    /// turn: both answers unmarked and identical.
    #[test]
    fn serve_early_mixed_group_falls_back_to_the_full_turn() {
        let workspace = two_library_workspace("serve-early-unit-mixed");
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("serve-early-unit-mixed")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session =
            Session::with_store(workspace.engine_config(), store, None).expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();

        // Reopen the unsettled window.
        let b = workspace.path("lib/b.dart");
        fs::write(&b, "import 'a.dart';\nvoid main() {\n  Foo? f = Foo();\n  f.meth();\n  foo();\n  f.meth();\n}\n")
            .expect("rewrite b.dart");
        session
            .queue_disk_changes(&[b])
            .expect("disk changes queue");

        let a = workspace.path("lib/a.dart");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: vec![dartq_commands::analyze::Target::File(a.clone())],
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: true,
            },
        );
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: vec![dartq_commands::analyze::Target::File(a)],
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let get = |id: i64| {
            turn.answers
                .iter()
                .find(|(rid, _)| *rid == RequestId::Num(id))
                .and_then(|(_, answer)| answer.as_ref().ok())
                .expect("the ask answers")
                .as_value()
                .into_owned()
        };
        let early = get(2);
        let plain = get(3);
        assert!(early.get("settle").is_none(), "mixed group: {early}");
        assert!(plain.get("settle").is_none(), "mixed group: {plain}");
        assert_eq!(early, plain, "the full turn served both identically");
        assert!(
            session.settled.contains(&session.default_context),
            "the fallback full turn settles the context"
        );
    }

    /// The session-wide opt-in (`SessionRuntime::serve_early`, the
    /// `--serve-early` flag's session seam): every analyze ask answers
    /// early, marked — including one that spelled no `serve_early`.
    #[test]
    fn serve_early_session_flag_opts_every_analyze_in() {
        let workspace = two_library_workspace("serve-early-unit-flag");
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("serve-early-unit-flag")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session = Session::with_runtime(
            workspace.engine_config(),
            Vec::new(),
            Some(store),
            None,
            SessionRuntime {
                serve_early: true,
                ..SessionRuntime::default()
            },
        )
        .expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();

        let b = workspace.path("lib/b.dart");
        fs::write(&b, "import 'a.dart';\nvoid main() {\n  Foo? f = Foo();\n  f.meth();\n  foo();\n  f.meth();\n}\n")
            .expect("rewrite b.dart");
        session
            .queue_disk_changes(&[b])
            .expect("disk changes queue");

        // No serve_early spelled — the session flag sets it.
        let a = workspace.path("lib/a.dart");
        let answer = analyze_answer(
            &mut session,
            1,
            vec![dartq_commands::analyze::Target::File(a)],
            false,
        );
        assert_eq!(
            answer["settle"],
            serde_json::json!("may-precede-settle"),
            "the session flag marks the answer: {answer}"
        );
    }

    /// The deferred settle: after a serve-early turn the context records
    /// the settle debt (`settle_owed`) and re-queues its read, so the NEXT
    /// drain runs the full turn — publishes flow and the context settles —
    /// with no further client input.
    #[test]
    fn serve_early_requeues_the_deferred_settle() {
        let workspace = two_library_workspace("serve-early-unit-requeue");
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("serve-early-unit-requeue")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session =
            Session::with_store(workspace.engine_config(), store, None).expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();
        assert!(session.settled.contains(&session.default_context));

        // Dirty + ask early in the same drain.
        let b = workspace.path("lib/b.dart");
        fs::write(&b, "import 'a.dart';\nvoid main() {\n  Foo? f = Foo();\n  f.meth();\n  foo();\n  f.meth();\n}\n")
            .expect("rewrite b.dart");
        session
            .queue_disk_changes(&[b])
            .expect("disk changes queue");
        let a = workspace.path("lib/a.dart");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: vec![dartq_commands::analyze::Target::File(a)],
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: true,
            },
        );
        let turn = session.service();
        assert_eq!(turn.answers.len(), 1, "only the ask answered");
        assert!(
            !session.settled.contains(&session.default_context),
            "still unsettled after the early turn"
        );
        assert!(
            session.settle_owed.contains(&session.default_context),
            "the early turn recorded the settle debt"
        );
        assert!(
            !session.reads.is_empty(),
            "the deferred settle re-queued a read"
        );

        // The next drain (no new input — the re-queued read alone) runs
        // the settle: publishes flow, the context marks settled.
        let turn = session.service();
        assert!(
            session.settled.contains(&session.default_context),
            "the deferred settle ran and settled the context"
        );
        assert!(
            session.settle_owed.is_empty(),
            "the settle debt drained with the full turn"
        );
        assert!(
            turn.answers.is_empty(),
            "the settle turn carries no answers"
        );
    }

    /// The warm-turn answer cache never serves a marked answer: the early
    /// group returns before the cache is consulted (the marked bytes
    /// structurally never enter it, #4297), and a later plain ask on the
    /// same file answers the settled bytes (no marker).
    #[test]
    fn serve_early_answers_never_enter_the_warm_cache() {
        let workspace = two_library_workspace("serve-early-unit-cache");
        let store = SnapshotStore::open(SnapshotConfig {
            root: Some(store_root("serve-early-unit-cache")),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
        })
        .expect("store opens on a temp root");
        let mut session =
            Session::with_store(workspace.engine_config(), store, None).expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();

        // Reopen the unsettled window and ask early with a rendered format
        // (the only cacheable shape).
        let b = workspace.path("lib/b.dart");
        fs::write(&b, "import 'a.dart';\nvoid main() {\n  Foo? f = Foo();\n  f.meth();\n  foo();\n  f.meth();\n}\n")
            .expect("rewrite b.dart");
        session
            .queue_disk_changes(&[b])
            .expect("disk changes queue");
        let a = workspace.path("lib/a.dart");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: vec![dartq_commands::analyze::Target::File(a.clone())],
                format: Some(crate::commands::RenderFormat::Lon),
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: true,
            },
        );
        let turn = session.service();
        let early = turn
            .answers
            .iter()
            .find(|(rid, _)| *rid == RequestId::Num(2))
            .and_then(|(_, answer)| answer.as_ref().ok())
            .expect("the serve-early ask answers")
            .as_value()
            .into_owned();
        assert_eq!(early["settle"], serde_json::json!("may-precede-settle"));

        // Drain the deferred settle so the context is settled again.
        let _ = session.service();
        assert!(session.settled.contains(&session.default_context));

        // A plain rendered ask on the same file: unmarked, and its bytes
        // are the settled face — never the cached marked answer.
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: vec![dartq_commands::analyze::Target::File(a)],
                format: Some(crate::commands::RenderFormat::Lon),
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let plain = turn
            .answers
            .iter()
            .find(|(rid, _)| *rid == RequestId::Num(3))
            .and_then(|(_, answer)| answer.as_ref().ok())
            .expect("the plain ask answers")
            .as_value()
            .into_owned();
        assert!(
            plain.get("settle").is_none(),
            "the plain ask answers unmarked: {plain}"
        );
        assert!(
            plain["stdout"].as_str().is_some_and(|s| !s.is_empty()),
            "the rendered answer carries stdout: {plain}"
        );
    }

    // ---- serve-early repairs (#4297) ----

    /// #4297 (P1): the session-wide flag ORs `serve_early` into every
    /// analyze ask AFTER parsing, so a path-less ask — which the
    /// parse-level guard refuses — arrives flagged. It used to contribute
    /// no aim and never block the early path: one sibling file ask pulled
    /// the whole group onto it, and the path-less answer covered the whole
    /// default target while carrying only the aim libraries' rows, marked.
    /// The path-less ask now forces the group's full turn, unmarked.
    #[test]
    fn serve_early_session_flag_pathless_batch_takes_the_full_turn() {
        let workspace = two_library_workspace("serve-early-unit-pathless");
        let mut session = Session::with_runtime(
            workspace.engine_config(),
            Vec::new(),
            Some(store_at(store_root("serve-early-unit-pathless"))),
            None,
            SessionRuntime {
                serve_early: true,
                ..SessionRuntime::default()
            },
        )
        .expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();

        // Reopen the unsettled window with a NEW diagnostic in b.dart, so
        // a partial (a.dart-only) answer is observably short.
        let b = workspace.path("lib/b.dart");
        fs::write(&b, "import 'a.dart';\nvoid main() { doesNotExist(); }\n")
            .expect("rewrite b.dart");
        session
            .queue_disk_changes(std::slice::from_ref(&b))
            .expect("disk changes queue");
        let a = workspace.path("lib/a.dart");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: vec![dartq_commands::analyze::Target::File(a)],
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: Vec::new(),
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: false,
            },
        );
        let turn = session.service();
        let eager = answered_payload(&turn, 2).as_value().into_owned();
        let pathless = answered_payload(&turn, 3).as_value().into_owned();
        assert!(
            pathless.get("settle").is_none(),
            "the path-less ask answers unmarked: {pathless}"
        );
        assert!(
            eager.get("settle").is_none(),
            "the sibling ask answered by the same full turn is unmarked: {eager}"
        );
        let files: Vec<&str> = pathless["diags"]
            .as_array()
            .expect("diags array")
            .iter()
            .filter_map(|row| row["file"].as_str())
            .collect();
        assert!(
            files.iter().any(|file| file.ends_with("lib/b.dart")),
            "the full turn's b.dart row rides the path-less answer: {files:?}"
        );
        assert!(
            session.settled.contains(&session.default_context),
            "the fallback full turn settles the context"
        );

        // The path-less answer equals a settled full turn's rows.
        let settled = analyze_answer(&mut session, 4, Vec::new(), false);
        assert!(settled.get("settle").is_none(), "settled ask unmarked");
        assert_eq!(
            pathless["diags"], settled["diags"],
            "the path-less answer is the full-turn rows"
        );
    }

    /// #4297 (P2): a serve-early turn on a declared context owes its
    /// settle — the old re-queue drained a zero-request read there, which
    /// no-opped (no publish duty, no requests), so the fork never settled
    /// and every later ask stayed on the early path. The debt runs the
    /// owed full turn on whatever context owes it.
    #[test]
    fn serve_early_settle_debt_runs_on_a_declared_context() {
        let workspace = two_library_workspace("serve-early-unit-debt-fork");
        let pool = dartq_engine::ContentPool::new();
        let mut base = workspace.engine_config();
        base.store = dartq_engine::pooled_memory_store(&pool);
        let mut session = Session::with_contexts(
            base,
            [fork_config(&workspace, &pool)],
            Some(store_at(store_root("serve-early-unit-debt-fork"))),
            None,
        )
        .expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();
        let fork = session.route(Some("t"));

        // The fork's first ask forms its libraries (a full turn: no
        // standing library exists to aim at yet), so the fork starts
        // settled and a later edit is the only thing reopening it.
        let a = workspace.path("lib/a.dart");
        let warm = analyze_answer_in(
            &mut session,
            1,
            Some("t"),
            vec![dartq_commands::analyze::Target::File(a.clone())],
            false,
        );
        assert!(
            warm.get("settle").is_none(),
            "the fork's first ask answers unmarked: {warm}"
        );
        assert!(
            session.settled.contains(&fork),
            "the first ask settled the fork"
        );

        // A write reopens every context's settle (content is not a fork
        // dimension); the default context's publish read then drains its
        // own full turn, leaving the fork unsettled.
        let b = workspace.path("lib/b.dart");
        fs::write(
            &b,
            "import 'a.dart';\nvoid main() {\n  Foo? f = Foo();\n  f.meth();\n  foo();\n  f.meth();\n}\n",
        )
        .expect("rewrite b.dart");
        session
            .queue_disk_changes(std::slice::from_ref(&b))
            .expect("disk changes queue");
        let _ = session.service();
        assert!(
            !session.settled.contains(&fork),
            "the write reopened the fork's settle"
        );

        // The fork's serve-early ask answers early, marked, on its formed
        // libraries.
        let early = analyze_answer_in(
            &mut session,
            2,
            Some("t"),
            vec![dartq_commands::analyze::Target::File(a.clone())],
            true,
        );
        assert_eq!(
            early["settle"],
            serde_json::json!("may-precede-settle"),
            "the fork's early answer is marked: {early}"
        );
        assert!(
            session.settle_owed.contains(&fork),
            "the fork owes the settle the early turn deferred"
        );

        // The next drain — the re-queued read alone — runs the owed full
        // turn on the fork.
        let turn = session.service();
        assert!(turn.answers.is_empty(), "the settle turn answers nothing");
        assert!(
            session.settled.contains(&fork),
            "the fork's full turn ran and settled the context"
        );
        assert!(session.settle_owed.is_empty(), "the debt drained");

        // Visible proof: the fork's next serve-early ask answers unmarked.
        let again = analyze_answer_in(
            &mut session,
            3,
            Some("t"),
            vec![dartq_commands::analyze::Target::File(a)],
            true,
        );
        assert!(
            again.get("settle").is_none(),
            "the settled fork degrades to the plain face: {again}"
        );
    }

    /// #4297 (P2): under continuous sync+ask intake the settle read used
    /// to attach the next ask and re-enter the early gate forever —
    /// `publishes_due` never drained. The debt makes the next read the
    /// settle turn: the full analysis runs between intakes, the publish
    /// diff goes out, and the attached ask answers unmarked.
    #[test]
    fn serve_early_settle_debt_drains_between_interleaved_intakes() {
        let workspace = two_library_workspace("serve-early-unit-debt-starve");
        let mut session = Session::with_store(
            workspace.engine_config(),
            store_at(store_root("serve-early-unit-debt-starve")),
            None,
        )
        .expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();
        assert!(session.settled.contains(&session.default_context));

        // Round A: a sync + a serve-early ask share one drain. The early
        // turn answers, the settle stays owed, the diff stays due.
        let b = workspace.path("lib/b.dart");
        fs::write(&b, "import 'a.dart';\nvoid main() { doesNotExist(); }\n")
            .expect("rewrite b.dart");
        session
            .queue_disk_changes(std::slice::from_ref(&b))
            .expect("disk changes queue");
        let a = workspace.path("lib/a.dart");
        session.queue_command(
            RequestId::Num(2),
            Request::Analyze {
                targets: vec![dartq_commands::analyze::Target::File(a.clone())],
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: true,
            },
        );
        let turn = session.service();
        let early = answered_payload(&turn, 2).as_value().into_owned();
        assert_eq!(
            early["settle"],
            serde_json::json!("may-precede-settle"),
            "the early turn answers marked: {early}"
        );
        assert!(session.publishes_due, "the early turn left the diff due");
        assert!(
            session.settle_owed.contains(&session.default_context),
            "the settle is owed"
        );

        // Round B: another sync + another serve-early ask, one drain — the
        // shape that used to starve the settle forever.
        fs::write(
            &b,
            "import 'a.dart';\nvoid main() { doesNotExist(); doesNotExist(); }\n",
        )
        .expect("rewrite b.dart again");
        session
            .queue_disk_changes(std::slice::from_ref(&b))
            .expect("disk changes queue");
        session.queue_command(
            RequestId::Num(3),
            Request::Analyze {
                targets: vec![dartq_commands::analyze::Target::File(a)],
                format: None,
                verbosity: Verbosity::Compact,
                agent: None,
                context: None,
                serve_early: true,
            },
        );
        let turn = session.service();
        let second = answered_payload(&turn, 3).as_value().into_owned();
        assert!(
            second.get("settle").is_none(),
            "the settle turn answered the attached ask unmarked: {second}"
        );
        assert!(
            !session.publishes_due,
            "the settle turn drained the due publish diff"
        );
        assert!(
            turn.publishes
                .iter()
                .any(|publish| publish.uri.contains("lib/b.dart")),
            "the diff's push went out: {:?}",
            turn.publishes
                .iter()
                .map(|publish| publish.uri.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            session.settled.contains(&session.default_context),
            "the settle turn settled the context"
        );
        assert!(session.settle_owed.is_empty(), "the debt drained");
    }

    /// #4297 (P2): the session flag used to make every ask non-cacheable
    /// for the session's life (the `answer_key` `serve_early: false` leg),
    /// settled contexts included — exactly where the plain full answer is
    /// the cheapest correct one. Cacheability follows the answering path:
    /// the early group bypasses the cache, the full path serves/stores.
    #[test]
    fn serve_early_flagged_session_serves_the_cache_when_settled() {
        let workspace = two_library_workspace("serve-early-unit-flag-cache");
        let mut session = Session::with_runtime(
            workspace.engine_config(),
            Vec::new(),
            Some(store_at(store_root("serve-early-unit-flag-cache"))),
            None,
            SessionRuntime {
                serve_early: true,
                ..SessionRuntime::default()
            },
        )
        .expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();
        assert!(session.settled.contains(&session.default_context));

        let a = workspace.path("lib/a.dart");
        let ask = || Request::Analyze {
            targets: vec![dartq_commands::analyze::Target::File(a.clone())],
            format: Some(crate::commands::RenderFormat::Lon),
            verbosity: Verbosity::Compact,
            agent: None,
            context: None,
            serve_early: false,
        };
        session.queue_command(RequestId::Num(2), ask());
        let turn = session.service();
        let first = answered_payload(&turn, 2);

        session.queue_command(RequestId::Num(3), ask());
        let turn = session.service();
        let second = answered_payload(&turn, 3);
        assert!(
            matches!(&second, AnswerPayload::Wire(_)),
            "the flagged session's settled context answers from the cache"
        );
        assert_eq!(
            first.as_bytes().as_ref(),
            second.as_bytes().as_ref(),
            "the cached answer is byte-identical"
        );
        assert!(
            second.as_value().get("settle").is_none(),
            "the cached answer is unmarked"
        );
    }

    /// #4297 (P3): an interned path with no owning library (a refused
    /// batch's ceiling anchor — an id, never content or residency) is not
    /// an aim: the engine would widen that turn to the whole workspace, so
    /// the daemon takes the full turn itself — unmarked, settling —
    /// instead of marking it pre-settle and skipping the settle.
    #[test]
    fn serve_early_aim_without_a_library_takes_the_full_turn() {
        let workspace = two_library_workspace("serve-early-unit-aimless");
        let mut session = Session::with_store(
            workspace.engine_config(),
            store_at(store_root("serve-early-unit-aimless")),
            None,
        )
        .expect("session");
        session.sweep().expect("sweep");
        let _ = session.service();
        assert!(session.settled.contains(&session.default_context));

        // Trip the live-path ceiling: the batch's first path is interned
        // for the degrade row only — an id with no content and no library.
        let live = session.engine(session.default_context).file_table().len();
        session.set_live_path_cap(live + 1);
        let churn = workspace.path("lib/churn_0.dart");
        fs::write(&churn, CLEAN_MAIN).expect("write churn");
        let roomie = workspace.path("lib/churn_1.dart");
        fs::write(&roomie, CLEAN_MAIN).expect("write roomie");
        session
            .queue_disk_changes(&[churn.clone(), roomie])
            .expect_err("the over-ceiling batch is refused");
        let anchor = session
            .engine(session.default_context)
            .file_table()
            .try_file_id(&churn)
            .expect("the refusal interns its anchor");
        assert!(
            session
                .engine(session.default_context)
                .library_of(anchor)
                .is_none(),
            "the ceiling anchor has no library"
        );

        // Reopen the unsettled window, then ask the library-less aim.
        let b = workspace.path("lib/b.dart");
        fs::write(&b, "import 'a.dart';\nvoid main() { doesNotExist(); }\n")
            .expect("rewrite b.dart");
        session
            .queue_disk_changes(std::slice::from_ref(&b))
            .expect("the sync admits under the ceiling");
        let answer = analyze_answer(
            &mut session,
            2,
            vec![dartq_commands::analyze::Target::File(churn)],
            true,
        );
        assert!(
            answer.get("settle").is_none(),
            "the library-less aim takes the full turn unmarked: {answer}"
        );
        assert!(
            session.settled.contains(&session.default_context),
            "the full turn settles the context"
        );
        assert!(
            session.settle_owed.is_empty(),
            "no settle debt is owed after a full turn"
        );
    }
}
