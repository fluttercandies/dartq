//! The machine-wide job gate: one ledger every heavy dartq face leases
//! from — resident analysis servers and session daemons, per-run official
//! analyses, in-process engine runs, test runs and Flutter builds — for
//! two limits at once: how many jobs run (`memory.max_concurrent`) and how
//! much memory they hold together (`memory.max_percent`). The count limit
//! is on jobs *running*: an idle resident holds memory only.
//!
//! A face that only sees its own children sizes itself against memory
//! another face is about to take; two budgets that ignore each other add
//! up past the machine. The ledger is the one place they meet.
//!
//! * **Holders.** Each lease is a file `h-<pid>-<rand>.json` under
//!   `<cache>/dartq/ledger/`, exclusively `flock`ed by its owner for the
//!   lease's life. The record names the bytes leased, the process tree to
//!   measure, the face, whether it holds a job slot (and the cap its owner
//!   declared), and whether (and how) the holder may be released. A file
//!   whose lock is free belongs to a dead owner: the kernel dropped the
//!   lock at exit, so a crashed holder frees its lease by itself, and the
//!   next scan removes the file.
//! * **Slots.** A job is admitted only while `holders + 1` fits the
//!   strictest cap among the requester and every slot holder: a worktree
//!   that declares 1 never runs beside anything. A job without a recorded
//!   peak (nor a peer's to borrow) is *unsized*; one unsized job runs at a
//!   time, so first runs on a fresh machine serialize until peaks exist.
//!   A holder that measures its peak marks its own record sized at once
//!   ([`Lease::record_peak`]), which frees the first-run slot, and a
//!   waiting request re-reads its sizing on every poll, so it borrows that
//!   peak as soon as it is recorded. Only a first run under way occupies
//!   the slot: an unsized resident that sits idle (releasable, busy lock
//!   free) does not. The first-run slot never releases anyone: it only
//!   waits.
//! * **Residents.** A resident holds a slot only while it computes: it
//!   gives the slot up when it turns idle ([`Lease::leave_slot`]) and
//!   keeps its memory booked, and it takes a slot back before its next
//!   run ([`Lease::take_slot`]), waiting in the same line as every slot
//!   request. An answer that computes nothing needs no slot. Idle
//!   residents never fill the count, so they live side by side under
//!   `max_concurrent: 1`; memory alone releases them. (A slot holder whose
//!   busy lock is free — a resident of an older dartq that holds its slot
//!   for life — still counts, and a count shortfall still releases it.)
//! * **Peaks.** Each face records its peaks under `peaks/`, one file per
//!   key holding the face and the bytes. A job without a peak of its own
//!   borrows the largest of its face: a live sized holder's or a recorded
//!   one under any key.
//! * **Accounting.** A holder counts `max(lease, live tree RSS)`, so one
//!   that grew past its lease is not undercounted. Trees nest (a debug
//!   app inside a session daemon's tree): a tree stops at another
//!   holder's root, whose subtree that holder counts.
//! * **Budget.** `max_percent` of physical memory (default 90). A request
//!   larger than the whole budget is clamped to it: it runs alone instead
//!   of waiting forever.
//! * **Availability.** The request plus the growth current holders still
//!   owe (`Σ max(0, lease − RSS)`) must also fit in the memory the OS
//!   reports available, minus a reserve of `max((100 − max_percent)% of
//!   physical, 2 GiB)`: what accounts for everything outside the ledger
//!   (the user's IDE, the Gradle daemons a build leaves behind, the OS
//!   itself on a small machine). An unreadable figure skips the check.
//!   The figure is the memory a job gets without compressing or swapping
//!   anyone ([`crate::memory::sample`]). A job with no other job running
//!   needs only its least in that figure (the reserve is the cushion for
//!   a crowd); short even of that, it waits for the host
//!   (`Shortfall::Host`).
//! * **Pressure.** The OS's level ([`crate::memory::sample`]): at warn a
//!   slot job starts only while no other job runs, at critical nothing
//!   starts; residents shed their idle state ([`Pressure::tick`]).
//! * **Host waits.** A wait on the host itself — critical pressure, or a
//!   lone job short of clean memory — gives up after [`HOST_WAIT`]
//!   ([`Error::Host`]): dartq cannot end it, the user can.
//! * **Admission.** Under one gate lock. Slot requests wait in arrival
//!   order (waiter tickets `w-<seq>-<pid>.lock`, locked by their waiter).
//!   On a memory or count shortfall, idle releasable holders are released
//!   least recently used first, only as far as the shortfall needs, never
//!   one whose busy lock is held; otherwise (and always for the first-run
//!   slot) the requester waits — one note, polling,
//!   bounded by its deadline. A wait that times out names the holders.
//! * **Nesting.** A slot holder passes its token to its descendants
//!   ([`TOKEN_ENV`]); a request carrying a live holder's token joins that
//!   slot instead of waiting behind it.
//! * **Bookings.** Debug apps and interactive `flutter run` hold no slot
//!   and never wait: [`book`] records their memory so every other
//!   admission sees it.
//!
//! Waits never hold the gate. The module is unix-only (`flock`);
//! elsewhere callers run ungated.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use crate::memory::Level;

/// Overrides physical memory, in bytes: a deterministic budget for tests.
pub const TOTAL_ENV: &str = "DARTQ_MEMORY_TOTAL_BYTES";
/// Overrides the OS-reported available memory, in bytes.
pub const AVAILABLE_ENV: &str = crate::memory::AVAILABLE_ENV;
/// Overrides the ledger directory (an isolated ledger for tests and CI).
pub const DIR_ENV: &str = "DARTQ_LEDGER_DIR";
/// Overrides `memory.max_concurrent` (`0` is unlimited).
pub const CAP_ENV: &str = "DARTQ_MAX_CONCURRENT";
/// The token a slot holder passes to its descendants.
pub const TOKEN_ENV: &str = "DARTQ_LEDGER_TOKEN";
/// The default `memory.max_percent`.
pub const DEFAULT_MAX_PERCENT: u8 = 90;
/// The lease of a face with no recorded peak and no peer to borrow from.
pub const DEFAULT_LEASE: u64 = 1 << 30;
/// The reserve's floor: `max_percent` may describe a big machine's share,
/// but a host always keeps at least this much for itself — the OS, the
/// desktop, the editors the ledger does not see. 2 GiB is what keeps a
/// memory-tight Mac responsive under swap pressure.
pub const RESERVE_FLOOR: u64 = 2 << 30;

/// How often a waiter re-checks admission.
const POLL: Duration = Duration::from_millis(250);
/// How often a waiter repeats its note: what it waits for, how long it
/// has, and what the user can do about it.
const NOTE_EVERY: Duration = Duration::from_secs(15);
/// How long a wait on the host itself lasts before it gives up
/// ([`Error::Host`]); [`HOST_WAIT_ENV`] overrides it.
pub const HOST_WAIT: Duration = Duration::from_mins(5);
/// Overrides [`HOST_WAIT`], in seconds.
pub const HOST_WAIT_ENV: &str = "DARTQ_HOST_WAIT_SECS";
/// The phrase every [`Error::Host`] message carries: the faces that see
/// the message only as text (a resident's answer) map it to their exit
/// code by it ([`host_short`]).
pub const HOST_SHORT: &str = "host memory stayed short";
/// How long a released holder is given to exit before its lease is
/// treated as freed anyway (its file is still locked by a dying process).
const RELEASE_GRACE: Duration = Duration::from_secs(10);
/// How long a sized waiter keeps its birth ask before it re-sizes toward
/// [`DEFAULT_LEASE`]. A request sized at a recorded peak wants that
/// historical worst case for its whole wait — a wait sized at birth can
/// never shrink on its own — so on a host whose free band sits between
/// the default lease and the recorded peak the waiter parks at the gate
/// until its deadline, however long. The bound is past a peer's release
/// grace (10 s) and any transient contention, far under the minutes a
/// full analysis runs, and two orders under the 30-minute fault bound.
/// The run a decayed ask admits re-measures its real peak and records
/// it, so the under-booking self-corrects (the holder counts
/// `max(lease, live RSS)` while it runs, and the growth brake still
/// bounds its growth). FIFO order is untouched — the waiter keeps its
/// ticket — and only a memory shortfall decays: a count or first-run
/// shortfall is not the ask's size.
const SIZED_WAIT_DECAY: Duration = Duration::from_secs(30);

/// `--no-queue`: this process bypasses the gate.
static BYPASS: AtomicBool = AtomicBool::new(false);
/// The tokens of the slots this process holds.
static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The start of the oldest dead holder a scan collected since the last
/// [`take_dead`].
static DEAD: Mutex<Option<SystemTime>> = Mutex::new(None);

/// What a holder is, for notes and timeouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Face {
    AnalysisServer,
    Analyze,
    Engine,
    Session,
    Test,
    Build,
    Debug,
}

impl Face {
    fn noun(self) -> &'static str {
        match self {
            Self::AnalysisServer => "resident analyzer",
            Self::Analyze => "analyze run",
            Self::Engine => "engine run",
            Self::Session => "session daemon",
            Self::Test => "test run",
            Self::Build => "flutter build",
            Self::Debug => "debug app",
        }
    }
}

/// How a resident holder is released: SIGTERM to `pid` once `busy` (a
/// lock file the holder holds while it serves a request) is free.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Releasable {
    pub pid: u32,
    pub busy: PathBuf,
}

/// One lease request.
#[derive(Clone, Debug)]
pub struct Request {
    pub face: Face,
    /// What the holder serves, for notes (a worktree, a project).
    pub label: String,
    /// The bytes wanted.
    pub bytes: u64,
    /// The root of the process tree the lease accounts for; `None` until
    /// the holder spawns it ([`Lease::track`]).
    pub pid: Option<u32>,
    /// `Some` for a resident that may be released while idle.
    pub release: Option<Releasable>,
    /// Whether the job takes a slot (`false`: memory only).
    pub slot: bool,
    /// The requester's `memory.max_concurrent`; `0` is unlimited.
    pub cap: u32,
    /// Whether `bytes` is a measured peak ([`sizing`]).
    pub sized: bool,
    /// The key whose sizing an unsized slot request re-reads on every poll
    /// of its wait ([`sizing`]): it is admitted sized as soon as a peak of
    /// its own or of a peer of its face is recorded.
    pub peak_key: Option<String>,
    /// The analyzed Dart source size — [`sizing_with_source`]'s estimate
    /// input. `None` for callers that don't measure it.
    pub source_bytes: Option<u64>,
}

/// One holder file's record.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Record {
    face: Face,
    label: String,
    bytes: u64,
    pid: Option<u32>,
    release: Option<Releasable>,
    #[serde(default)]
    slot: bool,
    #[serde(default)]
    cap: u32,
    #[serde(default)]
    sized: bool,
    /// The owning process.
    #[serde(default)]
    owner: u32,
    /// When the lease was granted, in seconds since the epoch.
    #[serde(default)]
    since: u64,
}

/// A live holder as admission sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub face: Face,
    pub label: String,
    pub lease: u64,
    pub rss: u64,
    /// Last use: the holder file's mtime ([`Lease::touch`]).
    pub used: SystemTime,
    /// `Some(idle)` for a releasable holder: whether its busy lock is free.
    pub idle: Option<bool>,
    pub slot: bool,
    pub cap: u32,
    pub sized: bool,
    pub owner: u32,
    pub since: u64,
}

impl Holder {
    /// What the holder counts against the budget.
    fn counted(&self) -> u64 {
        self.lease.max(self.rss)
    }

    /// The growth it may still take inside its lease.
    fn owed(&self) -> u64 {
        self.lease.saturating_sub(self.rss)
    }
}

/// The machine's figures for one admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Figures {
    pub total: u64,
    /// `None` when the OS figure is unreadable: the check is skipped.
    pub available: Option<u64>,
    pub max_percent: u8,
    pub level: Level,
}

impl Figures {
    pub(crate) fn budget(self) -> u64 {
        percent(self.total, self.max_percent)
    }

    /// The memory kept free for everything outside the ledger (the IDE,
    /// the Gradle daemons a build leaves behind): `(100 − max_percent)%`
    /// of physical, never below [`RESERVE_FLOOR`] — 90% of a 16 GB machine
    /// leaves a 1.6 GB reserve, which is under what a frozen desktop needs.
    fn reserve(self) -> u64 {
        percent(self.total, 100 - self.max_percent).max(RESERVE_FLOOR)
    }
}

fn percent(bytes: u64, percent: u8) -> u64 {
    u64::try_from(u128::from(bytes) * u128::from(percent) / 100).unwrap_or(u64::MAX)
}

/// What one admission asks of the snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ask {
    /// The least bytes the job runs with, already clamped to the budget.
    pub min: u64,
    pub slot: bool,
    pub cap: u32,
    pub sized: bool,
    /// The requesting process: its own holders (a test run's slot beside
    /// the shard memory it asks for) never make it "not alone".
    pub owner: u32,
}

/// Why a request waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shortfall {
    Memory,
    /// `running` slot holders already fill `cap`.
    Count {
        running: usize,
        cap: u32,
    },
    /// Another unsized job runs.
    FirstRun,
    /// The host reads memory pressure: at warn one heavy job runs at a
    /// time, at critical none starts.
    Pressure(Level),
    /// No other job runs, and the host's clean memory (`available`
    /// bytes) is short of the job's least: only the host can end it.
    Host {
        available: u64,
    },
}

impl Shortfall {
    /// What the waiter waits for, as the note and the timeout say it.
    fn what(self, min: u64) -> String {
        match self {
            Self::Memory => format!("host memory ({} wanted)", gib(min)),
            Self::Count { running, cap } => {
                format!("a job slot ({running} of {cap} running)")
            }
            Self::FirstRun => {
                "the first-run slot (one job without a recorded peak at a time)".into()
            }
            Self::Pressure(Level::Critical) => {
                "host memory pressure to ease (critical: no job starts)".into()
            }
            Self::Pressure(_) => {
                "host memory pressure to ease (warn: one heavy job at a time)".into()
            }
            Self::Host { available } => format!(
                "host memory ({} wanted, {} free without swapping; no other dartq job runs)",
                gib(min),
                gib(available)
            ),
        }
    }

    /// Whether memory is what the wait is short of: freeing some helps.
    fn memory(self) -> bool {
        matches!(self, Self::Memory | Self::Pressure(_) | Self::Host { .. })
    }

    /// Whether only the host can end the wait: nothing dartq runs holds
    /// what it waits for.
    fn host(self) -> bool {
        matches!(self, Self::Pressure(Level::Critical) | Self::Host { .. })
    }

    /// The timeout's spelling: what was waited for, without the figures.
    fn resource(self) -> &'static str {
        match self {
            Self::Memory | Self::Host { .. } => "host memory",
            Self::Count { .. } => "a job slot",
            Self::FirstRun => "the first-run slot",
            Self::Pressure(_) => "host memory pressure to ease",
        }
    }
}

/// The admission decision over a snapshot.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    /// The ask fits after releasing these holders (indices, release
    /// order); `headroom` is the memory that fits then, at least `min`.
    Admit { release: Vec<usize>, headroom: u64 },
    /// The ask does not fit even with every idle releasable holder that
    /// would help gone.
    Wait(Shortfall),
}

/// The admission policy. Memory: what fits is the smaller of the budget
/// left after the counted holders and — with an available figure —
/// available memory minus the reserve minus the growth the holders still
/// owe. A slot ask also needs a free slot under the strictest cap, and an
/// unsized one no first run under way (an unsized slot holder other than
/// an idle resident). While short, the least recently used idle
/// releasable holder that would help goes: any for memory (it frees what
/// it counts and what it holds now plus what it owed), a slot holder for
/// the count. The first-run slot releases no one: the first run under way
/// ends by recording its peak or by exiting. A busy or non-releasable
/// holder always stays.
///
/// Pressure comes first: at critical nothing starts; at warn a slot job
/// starts only while no other job runs. A job short of memory with no
/// other job running ([`running`] — idle residents are released first)
/// needs only its least in the available figure: the reserve keeps room
/// for a crowd, and the job runs alone, as one job did under
/// `max_concurrent: 1` (the growth brake still bounds it). Short even of
/// that, it waits on the host ([`Shortfall::Host`]) — starting it would
/// push the host into swap.
pub(crate) fn decide(holders: &[Holder], ask: Ask, figures: Figures) -> Decision {
    match figures.level {
        Level::Critical => return Decision::Wait(Shortfall::Pressure(Level::Critical)),
        Level::Warn if ask.slot && holders.iter().any(|holder| running(holder, ask.owner)) => {
            return Decision::Wait(Shortfall::Pressure(Level::Warn));
        }
        _ => {}
    }
    let budget = figures.budget();
    let room = figures
        .available
        .map(|available| available.saturating_sub(figures.reserve()));
    let mut gone = vec![false; holders.len()];
    let mut idle: Vec<usize> = (0..holders.len())
        .filter(|&index| holders[index].idle == Some(true))
        .collect();
    idle.sort_by_key(|&index| holders[index].used);
    let mut release = Vec::new();
    loop {
        let live = holders
            .iter()
            .zip(&gone)
            .filter(|(_, gone)| !**gone)
            .map(|(holder, _)| holder);
        let counted: u64 = live.clone().map(Holder::counted).sum();
        let owed: u64 = live.clone().map(Holder::owed).sum();
        let freed: u64 = holders
            .iter()
            .zip(&gone)
            .filter(|(_, gone)| **gone)
            .map(|(holder, _)| holder.rss)
            .sum();
        let left = budget.saturating_sub(counted);
        let headroom = room.map_or(left, |room| {
            left.min(room.saturating_add(freed).saturating_sub(owed))
        });
        let shortfall = if headroom < ask.min {
            Some(Shortfall::Memory)
        } else if ask.slot {
            slot_shortfall(live, ask)
        } else {
            None
        };
        let Some(shortfall) = shortfall else {
            return Decision::Admit { release, headroom };
        };
        let helps = |holder: &Holder| match shortfall {
            Shortfall::Memory => true,
            Shortfall::Count { .. } => holder.slot,
            Shortfall::FirstRun | Shortfall::Pressure(_) | Shortfall::Host { .. } => false,
        };
        let Some(at) = idle
            .iter()
            .position(|&index| !gone[index] && helps(&holders[index]))
        else {
            let alone = !holders
                .iter()
                .zip(&gone)
                .any(|(holder, gone)| !gone && running(holder, ask.owner));
            if shortfall == Shortfall::Memory && alone {
                return match figures.available {
                    Some(available) if available.saturating_add(freed) < ask.min => {
                        Decision::Wait(Shortfall::Host { available })
                    }
                    _ => Decision::Admit {
                        release,
                        headroom: ask.min,
                    },
                };
            }
            return Decision::Wait(shortfall);
        };
        let index = idle.remove(at);
        gone[index] = true;
        release.push(index);
    }
}

/// Whether `holder` is a job under way that is not `owner`'s: a slot
/// holder other than an idle resident.
fn running(holder: &Holder, owner: u32) -> bool {
    holder.slot && holder.idle != Some(true) && holder.owner != owner
}

/// Whether the live slot holders leave `ask` a slot: the strictest
/// declared cap, then the one-unsized-job rule.
fn slot_shortfall<'a>(live: impl Iterator<Item = &'a Holder>, ask: Ask) -> Option<Shortfall> {
    let slots: Vec<&Holder> = live.filter(|holder| holder.slot).collect();
    let cap = slots
        .iter()
        .map(|holder| holder.cap)
        .chain([ask.cap])
        .filter(|&cap| cap > 0)
        .min();
    if let Some(cap) = cap
        && slots.len() >= cap as usize
    {
        return Some(Shortfall::Count {
            running: slots.len(),
            cap,
        });
    }
    if !ask.sized && slots.iter().any(|holder| first_run(holder)) {
        return Some(Shortfall::FirstRun);
    }
    None
}

/// Whether `holder` occupies the first-run slot: unsized and running — a
/// non-releasable job, or a resident whose busy lock is held. An idle
/// unsized resident has no first run under way.
fn first_run(holder: &Holder) -> bool {
    !holder.sized && holder.idle != Some(true)
}

/// Physical memory: [`TOTAL_ENV`] when set, else the OS figure, capped
/// by the process's cgroup memory limit ([`crate::memory::limit`]). `0`
/// when neither answers.
#[must_use]
pub fn total_memory() -> u64 {
    env_number(TOTAL_ENV)
        .filter(|&bytes| bytes > 0)
        .unwrap_or_else(|| {
            let physical = crate::proc::physical_memory();
            crate::memory::limit().map_or(physical, |limit| limit.min(physical))
        })
}

/// Memory the OS can hand a new job without compressing or swapping
/// anybody ([`crate::memory::available`]): [`AVAILABLE_ENV`] when set.
/// `None` when unreadable.
#[must_use]
pub fn available_memory() -> Option<u64> {
    crate::memory::available()
}

/// The job cap in force for a requester that declared `configured`:
/// [`CAP_ENV`] when set to a number, else `configured` (`0` unlimited).
#[must_use]
pub fn cap(configured: u32) -> u32 {
    env_number(CAP_ENV)
        .and_then(|cap| u32::try_from(cap).ok())
        .unwrap_or(configured)
}

fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

/// Makes every later request of this process run ungated (`--no-queue`).
pub fn bypass() {
    BYPASS.store(true, Ordering::Relaxed);
}

/// [`DIR_ENV`] when set, else `$XDG_CACHE_HOME|~/.cache` +
/// `dartq/ledger`: one ledger per user, the directory every dartq binary
/// of the user agrees on.
pub(crate) fn ledger_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(DIR_ENV).filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".cache")))
        .map(|cache| cache.join("dartq").join("ledger"))
}

/// The recorded peak of `key` (a face's stable identity: a project and
/// target, a worktree), in bytes.
#[must_use]
pub fn peak(key: &str) -> Option<u64> {
    peak_in(&ledger_dir()?, key)
}

fn peak_in(dir: &Path, key: &str) -> Option<u64> {
    read_peak(&dir.join("peaks").join(peak_file(key))).map(|peak| peak.bytes)
}

/// One recorded peak file. A file in any other shape (truncated,
/// foreign) is not a peak: `None`.
fn read_peak(path: &Path) -> Option<Peak> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// The recorded peaks of `face`, under any key.
fn face_peaks(dir: &Path, face: Face) -> impl Iterator<Item = u64> {
    face_peak_entries(dir, face).map(|(bytes, _)| bytes)
}

/// The recorded peaks of `face`, under any key, with their source sizes.
fn face_peak_entries(dir: &Path, face: Face) -> impl Iterator<Item = (u64, Option<u64>)> {
    fs::read_dir(dir.join("peaks"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .filter_map(move |entry| {
            let peak = read_peak(&entry.path())?;
            (peak.face == face).then_some((peak.bytes, peak.source_bytes))
        })
}

/// A peaks-store file.
#[derive(serde::Serialize, serde::Deserialize)]
struct Peak {
    face: Face,
    bytes: u64,
    /// The analyzed Dart source size the peak was measured on, for the
    /// ratio estimate that sizes unrecorded jobs of the same face.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_bytes: Option<u64>,
}

/// Records `bytes` as the peak of `key`, a job of `face` (the latest
/// run's, so a project that shrank books less next time).
pub fn record_peak(key: &str, face: Face, bytes: u64) {
    if let Some(dir) = ledger_dir() {
        record_peak_in(&dir, key, face, bytes, None);
    }
}

/// [`record_peak`] with the analyzed source size the peak was measured
/// on — the ratio estimate's input for unrecorded jobs of the same face.
pub fn record_peak_with_source(key: &str, face: Face, bytes: u64, source_bytes: u64) {
    if let Some(dir) = ledger_dir() {
        record_peak_in(&dir, key, face, bytes, Some(source_bytes));
    }
}

/// [`record_peak_with_source`] that never lowers a recorded peak: the
/// growth brake's observed figure is a lower bound (the job was still
/// growing when it yielded), so a re-queued job must be admitted on at
/// least the earlier full measurement. A normal completion still calls
/// [`record_peak_with_source`], so a project that shrank books less.
pub fn record_peak_floor(key: &str, face: Face, bytes: u64, source_bytes: u64) {
    if let Some(dir) = ledger_dir() {
        let floor = peak_in(&dir, key).unwrap_or(0).max(bytes);
        record_peak_in(&dir, key, face, floor, Some(source_bytes));
    }
}

/// The peaks store's file cap: unsized waiters re-scan `face_peak_entries`
/// every poll, so the store stays small. On record, files past
/// [`PEAK_FILES_MAX`] are deleted oldest-mtime-first down to the cap.
const PEAK_FILES_MAX: usize = 512;

fn record_peak_in(dir: &Path, key: &str, face: Face, bytes: u64, source_bytes: Option<u64>) {
    if bytes == 0 {
        return;
    }
    let dir = dir.join("peaks");
    let text = serde_json::to_string(&Peak {
        face,
        bytes,
        source_bytes,
    })
    .expect("a peak serializes");
    if fs::create_dir_all(&dir).is_ok() {
        let temp = dir.join(format!(".{}.{}", peak_file(key), std::process::id()));
        if fs::write(&temp, text).is_ok() {
            let _ = fs::rename(&temp, dir.join(peak_file(key)));
            trim_peaks(&dir);
        }
    }
}

/// Deletes the oldest peak files while more than [`PEAK_FILES_MAX`]
/// exist — mtime order, so fresh records and the just-written file stay.
fn trim_peaks(dir: &Path) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|entry| {
            entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .map(|mtime| (mtime, entry.path()))
        })
        .collect();
    let excess = entries.len().saturating_sub(PEAK_FILES_MAX);
    if excess == 0 {
        return;
    }
    entries.sort_by_key(|(mtime, _)| *mtime);
    for (_, path) in entries.into_iter().take(excess) {
        let _ = fs::remove_file(path);
    }
}

/// A key as a file name: alphanumerics kept, everything else `_`, plus a
/// hash of the whole key so two keys never share a file.
fn peak_file(key: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    let tail: String = key
        .chars()
        .rev()
        .take(48)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("{tail}-{hash:016x}")
}

/// The lease to book for `key` and whether it is a measurement: its
/// recorded peak, else the largest peak of `face` — a live sized holder's
/// or one recorded under any key — else [`DEFAULT_LEASE`], unsized: a
/// first run, which admission serializes with every other first run. An
/// unsized request names `key` as its [`Request::peak_key`] to be sized
/// while it waits.
///
/// For [`Face::AnalysisServer`], when `source_bytes` is `Some`, a peak's
/// `peak/source_bytes` ratio estimates this job's size. An estimated job
/// is sized: it runs in parallel with other sized/estimated jobs when
/// the budget admits, waits FIFO when it doesn't.
#[must_use]
pub fn sizing(key: &str, face: Face) -> (u64, bool) {
    sizing_with_source(key, face, None)
}

/// [`sizing`] with the analyzed source size for ratio-based estimates.
#[must_use]
pub fn sizing_with_source(key: &str, face: Face, source_bytes: Option<u64>) -> (u64, bool) {
    let Some(dir) = ledger_dir() else {
        return (DEFAULT_LEASE, false);
    };
    let holders: Vec<Holder> = scan(&dir).into_iter().map(|(_, holder)| holder).collect();
    sized_in(&dir, Some(key), face, &holders, source_bytes)
        .map_or((DEFAULT_LEASE, false), |bytes| (bytes, true))
}

/// The measured lease of a job: `key`'s recorded peak under `dir`, else
/// a ratio-based estimate when `source_bytes` is given and analyzer
/// peaks carry their own source sizes, else the largest peak of `face`,
/// live or recorded (a peer's). The face-peak borrow is skipped for a
/// [`Face::AnalysisServer`] job with known source bytes: a big peer's
/// peak under-estimates a small job's fixed analyzer base, so this job
/// falls through to `None` — unsized, the first-run slot.
fn sized_in(
    dir: &Path,
    key: Option<&str>,
    face: Face,
    holders: &[Holder],
    source_bytes: Option<u64>,
) -> Option<u64> {
    key.and_then(|key| peak_in(dir, key))
        .or_else(|| estimate(dir, face, source_bytes))
        .or_else(|| {
            if face == Face::AnalysisServer && source_bytes.is_some() {
                return None;
            }
            holders
                .iter()
                .filter(|holder| holder.face == face && holder.sized && holder.lease > 0)
                .map(|holder| holder.lease)
                .chain(face_peaks(dir, face))
                .max()
        })
}

/// The ratio estimate over comparable-scale recorded peaks: only a peak
/// whose source size is within `[S/4, 4·S]` of this job's `S` counts —
/// the analyzer's fixed base (SDK summaries) makes a tiny project's
/// peak/source ratio huge and a huge project's ratio small. Each
/// comparable peak gives the bound `peak × max(1, S / S_i)`: a bigger
/// project's peak is never scaled down (the base makes downward scaling
/// an under-estimate), a smaller one's is scaled up by at most 4×. The
/// estimate is the largest bound; `None` when no peak is comparable or
/// the bound could never be admitted (`> total − reserve`, a figure no
/// machine runs — the job is then unsized, the first-run slot).
fn estimate(dir: &Path, face: Face, source_bytes: Option<u64>) -> Option<u64> {
    if face != Face::AnalysisServer {
        return None;
    }
    let my_source = source_bytes?;
    if my_source == 0 {
        return None;
    }
    let bound = face_peak_entries(dir, face)
        .filter_map(|(peak, src)| src.map(|src| (peak, src)))
        .filter(|(_, src)| {
            *src > 0 && *src >= my_source.div_ceil(4) && *src <= my_source.saturating_mul(4)
        })
        .map(|(peak, src)| {
            let scale = u128::from(my_source).div_ceil(u128::from(src));
            u128::from(peak) * scale.max(1)
        })
        .max()?;
    let estimate = u64::try_from(bound).unwrap_or(u64::MAX);
    let cap = total_memory().saturating_sub(
        Figures {
            total: total_memory(),
            available: None,
            max_percent: DEFAULT_MAX_PERCENT,
            level: Level::Normal,
        }
        .reserve(),
    );
    (estimate <= cap).then_some(estimate)
}

/// The live leases: face, label and bytes of each holder (the view
/// `dartq` status faces and the enrolled faces' tests read).
#[must_use]
pub fn leases() -> Vec<(Face, String, u64)> {
    ledger_dir()
        .map(|dir| scan(&dir))
        .unwrap_or_default()
        .into_iter()
        .map(|(_, holder)| (holder.face, holder.label, holder.lease))
        .collect()
}

/// The live holders, measured (the view `dartq doctor processes` reads).
#[must_use]
pub fn holders() -> Vec<Holder> {
    ledger_dir()
        .map(|dir| scan(&dir))
        .unwrap_or_default()
        .into_iter()
        .map(|(_, holder)| holder)
        .collect()
}

/// The start of the oldest holder that died without returning its lease
/// since the last call: its children (compilers, test processes) may
/// outlive it, reparented and still holding their memory, and everything
/// they spawned is younger. The test face sweeps such orphans.
#[must_use]
pub fn take_dead() -> Option<SystemTime> {
    DEAD.lock().ok()?.take()
}

/// Whether this process runs inside a slot: one it holds, or one its
/// ancestor holds right now and passed down through [`TOKEN_ENV`].
#[must_use]
pub fn nested() -> bool {
    inherited_token().is_some()
}

/// The token this process passes to its children: its own slot's, else
/// the inherited one while its holder still holds a slot.
fn inherited_token() -> Option<String> {
    if let Some(token) = HELD.lock().ok().and_then(|held| held.last().cloned()) {
        return Some(token);
    }
    env_token(&ledger_dir()?)
}

/// The [`TOKEN_ENV`] token when it names a live holder under `dir` that
/// holds a slot now. A holder that left its slot (a session daemon hosting
/// a debug session) shelters nothing: a nested request then takes a slot
/// of its own, so the count cap still holds.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn env_token(dir: &Path) -> Option<String> {
    let token = std::env::var(TOKEN_ENV).ok().filter(|token| {
        token.starts_with("h-") && token.ends_with(".json") && !token.contains('/')
    })?;
    let mut file = File::open(dir.join(&token)).ok()?;
    // A held lock is a live holder; a free one is a dead holder's.
    if try_lock(&file).unwrap_or(true) {
        let _ = file.unlock();
        return None;
    }
    // The holder rewrites its record in place (truncate, then write), so
    // a read can land between the two: an unparsable read is retried.
    for _ in 0..3 {
        let mut text = String::new();
        if file.seek(std::io::SeekFrom::Start(0)).is_ok()
            && file.read_to_string(&mut text).is_ok()
            && let Ok(record) = serde_json::from_str::<Record>(&text)
        {
            return record.slot.then_some(token);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

/// Passes this process's slot to `command`'s child, so a dartq request
/// in that child joins the slot instead of waiting behind it.
pub fn inherit(command: &mut std::process::Command) {
    if let Some(token) = inherited_token() {
        command.env(TOKEN_ENV, token);
    }
}

/// Keeps a detached resident `command` would start out of this process's
/// slot: it outlives the slot, so it takes its own.
pub fn detach(command: &mut std::process::Command) {
    command.env_remove(TOKEN_ENV);
}

/// One flock attempt: `Ok(true)` taken, `Ok(false)` held elsewhere.
fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

/// A held flock, unlocked before its file closes. A lock left to the
/// close outlives it while another thread spawns a child: the spawn
/// copies this process's descriptors, close-on-exec ones too, and the
/// lock stays held until the child's exec closes the copy — so a peer
/// would read a released lock as held.
struct Locked(File);

impl Locked {
    fn lock(file: File) -> io::Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Whether no one holds `path`'s lock; a probe that takes it lets it go
/// at once ([`Locked`]).
fn free(path: &Path) -> bool {
    File::open(path).is_ok_and(|file| {
        let taken = try_lock(&file).unwrap_or(false);
        if taken {
            let _ = file.unlock();
        }
        taken
    })
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The live holders under `dir`, each with its tree measured from one
/// process snapshot. A holder file whose lock is free is a dead owner's:
/// it is removed, freeing its lease, and its start is kept for
/// [`take_dead`].
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn scan(dir: &Path) -> Vec<(PathBuf, Holder)> {
    let mut records = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let is_holder = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("h-") && name.ends_with(".json"));
        if !is_holder {
            continue;
        }
        let Ok(mut file) = File::open(&path) else {
            continue;
        };
        let live = match try_lock(&file) {
            Ok(taken) => !taken,
            Err(_) => continue,
        };
        let mut text = String::new();
        let record = file
            .read_to_string(&mut text)
            .ok()
            .and_then(|_| serde_json::from_str::<Record>(&text).ok());
        if !live {
            // The owner is gone; the lock is ours for the removal.
            let _ = fs::remove_file(&path);
            if let (Some(record), Ok(mut dead)) = (record, DEAD.lock()) {
                let since = UNIX_EPOCH + Duration::from_secs(record.since);
                *dead = Some(dead.map_or(since, |oldest| oldest.min(since)));
            }
            continue;
        }
        let Some(record) = record else {
            continue;
        };
        let used = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(UNIX_EPOCH);
        records.push((path, record, used));
    }
    let rows = crate::proc::table();
    let roots: Vec<u32> = records
        .iter()
        .filter_map(|(_, record, _)| record.pid)
        .collect();
    records
        .into_iter()
        .map(|(path, record, used)| {
            let rss = record.pid.map_or(0, |pid| {
                crate::proc::rss_of(&rows, &crate::proc::tree_excluding(&rows, pid, &roots))
            });
            let idle = record.release.as_ref().map(|release| free(&release.busy));
            let holder = Holder {
                face: record.face,
                label: record.label,
                lease: record.bytes,
                rss,
                used,
                idle,
                slot: record.slot,
                cap: record.cap,
                sized: record.sized,
                owner: record.owner,
                since: record.since,
            };
            (path, holder)
        })
        .collect()
}

/// A held lease. Dropping it removes the holder file and releases the
/// lock; a crashed owner's lock is released by the kernel.
#[derive(Debug)]
#[must_use = "dropping the lease frees it at once"]
pub struct Lease {
    path: PathBuf,
    file: File,
    record: Record,
    dir: PathBuf,
}

impl Lease {
    /// The bytes leased.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.record.bytes
    }

    /// Whether the lease holds a job slot.
    #[must_use]
    pub fn holds_slot(&self) -> bool {
        self.record.slot
    }

    /// Whether the lease books a measured peak.
    #[must_use]
    pub fn sized(&self) -> bool {
        self.record.sized
    }

    /// Records `peak` as `key`'s peak ([`record_peak`], under the lease's
    /// face) and books it in
    /// this lease at once: the record turns sized with `max(lease, peak)`
    /// bytes, so the holder leaves the first-run slot and a peer of its
    /// face can borrow the figure while it still runs.
    pub fn record_peak(&mut self, key: &str, peak: u64) {
        self.record_peak_with_source(key, peak, None);
    }

    /// [`record_peak`] with the analyzed source size — the ratio
    /// estimate's input for unrecorded jobs of the same face.
    pub fn record_peak_with_source(&mut self, key: &str, peak: u64, source_bytes: Option<u64>) {
        record_peak_in(&self.dir, key, self.record.face, peak, source_bytes);
        if peak == 0 || (self.record.sized && self.record.bytes >= peak) {
            return;
        }
        // Rewritten under the gate lock: an admission scan never reads
        // the record between its truncation and its write.
        let gate = open_gate(&self.dir).and_then(Locked::lock);
        self.record.sized = true;
        self.record.bytes = self.record.bytes.max(peak);
        self.write();
        drop(gate);
    }

    /// Names the process tree this lease accounts for, once spawned.
    pub fn track(&mut self, pid: u32) {
        // Rewritten under the gate lock, as in `record_peak_with_source`:
        // a scan that read the record truncated would skip the holder and
        // admit past its slot.
        let gate = open_gate(&self.dir).and_then(Locked::lock);
        self.record.pid = Some(pid);
        self.write();
        drop(gate);
    }

    /// Marks the holder used now: release order is least recently used.
    pub fn touch(&self) {
        let _ = self.file.set_modified(SystemTime::now());
    }

    /// Gives the slot up while keeping the memory booked: a resident that
    /// turns idle, or a session daemon that starts hosting a debug session.
    pub fn leave_slot(&mut self) {
        if !self.record.slot {
            return;
        }
        // Rewritten under the gate lock, as in `record_peak_with_source`.
        let gate = open_gate(&self.dir).and_then(Locked::lock);
        self.record.slot = false;
        self.write();
        drop(gate);
        unregister(&self.path);
    }

    /// Takes a job slot for the lease's next run (a resident turning busy),
    /// waiting in line with every slot request until `deadline` or `stop`:
    /// the strictest cap, the first-run slot and host pressure decide as
    /// for [`acquire`]. The lease's memory is booked already, so memory
    /// never holds it back. A lease that holds its slot returns at once; so
    /// does a process that holds another slot (the nesting rule: its work
    /// runs inside that one) or bypasses the gate — without a slot.
    ///
    /// # Errors
    ///
    /// As [`acquire_or_stop`].
    pub fn take_slot(
        &mut self,
        max_percent: u8,
        deadline: Instant,
        stop: &AtomicBool,
        on_note: impl FnMut(&str),
    ) -> Result<(), Error> {
        if BYPASS.load(Ordering::Relaxed) || HELD.lock().is_ok_and(|held| !held.is_empty()) {
            return Ok(());
        }
        self.take_slot_with(
            deadline,
            &|| stop.load(Ordering::Relaxed),
            on_note,
            host_figures(total_memory(), max_percent),
            host_waits(),
        )
    }

    /// [`Lease::take_slot`] over an explicit figures source, past the
    /// nesting rule (the tests' seam).
    fn take_slot_with(
        &mut self,
        deadline: Instant,
        stop: &dyn Fn() -> bool,
        on_note: impl FnMut(&str),
        figures: impl Fn() -> Figures,
        waits: Waits,
    ) -> Result<(), Error> {
        if self.record.slot {
            return Ok(());
        }
        let request = Request {
            face: self.record.face,
            label: self.record.label.clone(),
            bytes: self.record.bytes,
            pid: self.record.pid,
            release: self.record.release.clone(),
            slot: true,
            cap: self.record.cap,
            sized: self.record.sized,
            peak_key: None,
            source_bytes: None,
        };
        let (dir, own) = (self.dir.clone(), self.path.clone());
        admit_in(
            &dir,
            request,
            0,
            Some(&own),
            deadline,
            stop,
            on_note,
            figures,
            waits,
            |_, _| {
                self.record.slot = true;
                self.write();
                register(&self.path);
                Ok(())
            },
        )
    }

    fn write(&mut self) {
        use std::os::unix::fs::FileExt as _;
        let bytes = serde_json::to_vec(&self.record).expect("a record serializes");
        let _ = self.file.set_len(0);
        let _ = self.file.write_all_at(&bytes, 0);
        let _ = self.file.set_modified(SystemTime::now());
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        unregister(&self.path);
        // Removed while still locked, so no scan sees a free file.
        let _ = fs::remove_file(&self.path);
    }
}

fn token_of(path: &Path) -> Option<String> {
    path.file_name()?.to_str().map(str::to_owned)
}

fn register(path: &Path) {
    if let (Some(token), Ok(mut held)) = (token_of(path), HELD.lock()) {
        held.push(token);
    }
}

fn unregister(path: &Path) {
    if let (Some(token), Ok(mut held)) = (token_of(path), HELD.lock()) {
        held.retain(|held| *held != token);
    }
}

/// Why no lease was granted.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("timed out waiting for {what} held by other dartq runs: {holders}")]
    Timeout { what: &'static str, holders: String },
    #[error("job gate unavailable: {0}")]
    Io(#[from] io::Error),
    /// The caller's stop flag rose while it waited.
    #[error("stopped while waiting for the job gate")]
    Stopped,
    /// The wait was on the host itself (critical pressure, or a lone job
    /// short of clean memory) and outlasted [`HOST_WAIT`].
    #[error("{HOST_SHORT} for {waited}: waited for {what}. {advice}")]
    Host {
        waited: String,
        what: String,
        advice: String,
    },
}

/// Whether `message` is an [`Error::Host`]'s, as text.
#[must_use]
pub fn host_short(message: &str) -> bool {
    message.contains(HOST_SHORT)
}

/// Leases `request.bytes` (at least `min`, at most the request, both
/// clamped to the budget) from the ledger, waiting until `deadline`: for a
/// slot request, also a job slot. The grant is as large as fits.
/// `max_percent` is `memory.max_percent`; `on_note` receives the waiting
/// and release notes. `Ok(None)` runs ungated: `--no-queue`
/// ([`bypass`]), no ledger (no cache directory, no figure for physical
/// memory), or a slot request inside another process's slot (it joins
/// that slot; its memory is that holder's tree). A slot request of a
/// process that already holds a slot books memory only.
///
/// # Errors
///
/// [`Error::Timeout`] when `deadline` passes first; [`Error::Host`] when
/// a wait on the host itself outlasts [`HOST_WAIT`]; [`Error::Io`] when
/// the ledger directory cannot be used.
pub fn acquire(
    request: Request,
    min: u64,
    max_percent: u8,
    deadline: Instant,
    on_note: impl FnMut(&str),
) -> Result<Option<Lease>, Error> {
    acquire_or_stop(
        request,
        min,
        max_percent,
        deadline,
        &AtomicBool::new(false),
        on_note,
    )
}

/// [`acquire`] for a waiter that must stay responsive to a signal: the
/// wait ends with [`Error::Stopped`] once `stop` is set.
///
/// # Errors
///
/// As [`acquire`], plus [`Error::Stopped`].
pub fn acquire_or_stop(
    mut request: Request,
    min: u64,
    max_percent: u8,
    deadline: Instant,
    stop: &AtomicBool,
    on_note: impl FnMut(&str),
) -> Result<Option<Lease>, Error> {
    if BYPASS.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let Some(dir) = ledger_dir() else {
        return Ok(None);
    };
    let total = total_memory();
    if total == 0 {
        return Ok(None);
    }
    if joins(&mut request, &dir) {
        return Ok(None);
    }
    let stopped = || stop.load(Ordering::Relaxed);
    acquire_in(
        &dir,
        request,
        min,
        deadline,
        &stopped,
        on_note,
        host_figures(total, max_percent),
        host_waits(),
    )
}

/// The host's figures for one admission pass, sampled fresh each pass.
fn host_figures(total: u64, max_percent: u8) -> impl Fn() -> Figures {
    move || {
        let sample = crate::memory::sample();
        Figures {
            total,
            available: sample.available,
            max_percent: max_percent.clamp(1, 100),
            level: sample.level,
        }
    }
}

/// The wait bounds in force: [`HOST_WAIT_ENV`] shortens the host bound.
fn host_waits() -> Waits {
    Waits {
        decay: SIZED_WAIT_DECAY,
        host: env_number(HOST_WAIT_ENV).map_or(HOST_WAIT, Duration::from_secs),
    }
}

/// The bounds of one wait: [`SIZED_WAIT_DECAY`] and [`HOST_WAIT`],
/// shortened by tests.
#[derive(Clone, Copy)]
struct Waits {
    decay: Duration,
    host: Duration,
}

/// The nesting rule: a slot request of a process that holds a slot itself
/// books memory only; one carrying the token of an ancestor that holds a
/// slot now joins that slot (`true`: no lease of its own).
fn joins(request: &mut Request, dir: &Path) -> bool {
    if !request.slot {
        return false;
    }
    if HELD.lock().is_ok_and(|held| !held.is_empty()) {
        request.slot = false;
        return false;
    }
    env_token(dir).is_some()
}

/// Books `request.bytes` at once, without waiting and without a slot:
/// memory a debug app or an interactive `flutter run` takes whatever the
/// gate says, recorded so every other admission sees it. Never released.
/// `None` when the host has no ledger or the process bypasses it.
#[must_use]
pub fn book(request: Request) -> Option<Lease> {
    book_resident(Request {
        release: None,
        ..request
    })
}

/// [`book`] for a resident: the lease keeps `request.release`, so the gate
/// may release it while idle, and [`Lease::take_slot`] takes a slot for
/// its later gated runs. A resident serving a `--no-queue` ask books this
/// way instead of waiting in [`acquire`].
#[must_use]
pub fn book_resident(request: Request) -> Option<Lease> {
    if BYPASS.load(Ordering::Relaxed) {
        return None;
    }
    book_in(&ledger_dir()?, request)
}

/// [`book_resident`] over an explicit directory (the tests' seam).
fn book_in(dir: &Path, mut request: Request) -> Option<Lease> {
    fs::create_dir_all(dir).ok()?;
    request.slot = false;
    let _gate = open_gate(dir).and_then(Locked::lock).ok()?;
    hold(dir, &request, request.bytes).ok()
}

fn open_gate(dir: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("gate.lock"))
}

/// [`acquire`] over an explicit directory and figures source (the tests'
/// seam).
#[allow(clippy::too_many_arguments)]
fn acquire_in(
    dir: &Path,
    request: Request,
    min: u64,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
    on_note: impl FnMut(&str),
    figures: impl Fn() -> Figures,
    waits: Waits,
) -> Result<Option<Lease>, Error> {
    admit_in(
        dir,
        request,
        min,
        None,
        deadline,
        stop,
        on_note,
        figures,
        waits,
        |request, bytes| hold(dir, request, bytes).map(Some),
    )
}

/// The admission loop: waits until `request` is admitted, then `book`s
/// the grant (the request as admitted, the bytes) under the gate lock,
/// before any other admission scans. `own` is the caller's holder file
/// when it already holds a lease ([`Lease::take_slot`]): admission
/// decides over the others.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn admit_in<T>(
    dir: &Path,
    mut request: Request,
    mut min: u64,
    own: Option<&Path>,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
    mut on_note: impl FnMut(&str),
    figures: impl Fn() -> Figures,
    waits: Waits,
    mut book: impl FnMut(&Request, u64) -> io::Result<T>,
) -> Result<T, Error> {
    fs::create_dir_all(dir)?;
    // Unlocked on every way out ([`Locked`]).
    let gate = Locked(open_gate(dir)?);
    let started = Instant::now();
    let mut waiting: Option<Shortfall> = None;
    let mut noted = started;
    // Since when the wait is one only the host can end.
    let mut host_since: Option<Instant> = None;
    let mut released: Vec<(PathBuf, Instant)> = Vec::new();
    let mut ticket: Option<Ticket> = None;
    loop {
        gate.0.lock()?;
        if request.slot && ticket.is_none() {
            ticket = Some(Ticket::join(dir)?);
        }
        // A holder just released keeps its file until it exits; within the
        // grace it counts as gone (its memory is on the way out).
        released.retain(|(path, at)| path.exists() && at.elapsed() < RELEASE_GRACE);
        let holders: Vec<(PathBuf, Holder)> = scan(dir)
            .into_iter()
            .filter(|(path, _)| {
                Some(path.as_path()) != own && !released.iter().any(|(gone, _)| gone == path)
            })
            .collect();
        let snapshot: Vec<Holder> = holders.iter().map(|(_, holder)| holder.clone()).collect();
        // An unsized slot request takes a peak recorded while it waited
        // (its own key's, or a peer's of its face) and leaves the
        // first-run line.
        if request.slot
            && !request.sized
            && let Some(bytes) = sized_in(
                dir,
                request.peak_key.as_deref(),
                request.face,
                &snapshot,
                request.source_bytes,
            )
        {
            request.sized = true;
            request.bytes = bytes;
            min = min.min(bytes);
        }
        let figures = figures();
        let budget = figures.budget();
        // The clamp: a request past the whole budget runs alone.
        let want = request.bytes.min(budget);
        let ask = Ask {
            min: min.min(want),
            slot: request.slot,
            cap: request.cap,
            sized: request.sized,
            owner: std::process::id(),
        };
        let ahead = ticket.as_ref().map_or(0, |ticket| ticket.ahead(dir));
        let decision = if ahead > 0 {
            None
        } else {
            Some(decide(&snapshot, ask, figures))
        };
        match decision {
            Some(Decision::Admit { release, headroom }) => {
                let mut pending = false;
                for index in release {
                    let (path, holder) = &holders[index];
                    if release_holder(path) {
                        on_note(&format!(
                            "dartq: released the idle {} of {} to make room",
                            holder.face.noun(),
                            holder.label
                        ));
                        released.push((path.clone(), Instant::now()));
                        pending = true;
                    }
                }
                if !pending {
                    let bytes = want.min(headroom).max(ask.min);
                    let booked = book(&request, bytes);
                    drop(ticket);
                    drop(gate);
                    if waiting.is_some() && booked.is_ok() {
                        on_note("dartq: admitted");
                    }
                    return booked.map_err(Error::Io);
                }
                // Released holders free their memory as they exit: the
                // next pass re-measures before admitting.
            }
            Some(Decision::Wait(shortfall)) => {
                if !shortfall.host() {
                    host_since = None;
                } else if let since = *host_since.get_or_insert_with(Instant::now)
                    && since.elapsed() >= waits.host
                {
                    drop(ticket);
                    drop(gate);
                    return Err(Error::Host {
                        waited: span(since.elapsed()),
                        what: shortfall.what(ask.min),
                        advice: advice(&snapshot, true),
                    });
                }
                if waiting.is_none() || noted.elapsed() >= NOTE_EVERY {
                    noted = Instant::now();
                    let bound = host_since.map_or_else(String::new, |since| {
                        format!(
                            "; giving up in {}",
                            span(waits.host.saturating_sub(since.elapsed()))
                        )
                    });
                    let still = if waiting.is_some() {
                        format!("still waiting ({} so far)", span(started.elapsed()))
                    } else {
                        "waiting".to_owned()
                    };
                    on_note(&format!(
                        "dartq: {still} for {}; held by {}{bound}. {}",
                        shortfall.what(ask.min),
                        describe(&snapshot),
                        advice(&snapshot, shortfall.memory())
                    ));
                }
                // Bounded decay: a sized wait the ledger keeps turning
                // away on memory re-sizes toward the default lease once
                // past the bound — the sticky-peak park (a wait sized at
                // birth can never shrink on its own) ends in a smaller
                // ask, never in a silent park to the deadline. The wait
                // keeps its ticket; only the ask shrinks.
                if matches!(shortfall, Shortfall::Memory | Shortfall::Host { .. })
                    && request.sized
                    && request.bytes > DEFAULT_LEASE
                    && started.elapsed() >= waits.decay
                {
                    on_note(&format!(
                        "dartq: {} has not fit for {}s; re-sizing the ask to the {} default lease",
                        gib(request.bytes),
                        started.elapsed().as_secs(),
                        gib(DEFAULT_LEASE)
                    ));
                    request.bytes = DEFAULT_LEASE;
                    min = min.min(DEFAULT_LEASE);
                }
                waiting = Some(shortfall);
            }
            None => {
                host_since = None;
                if waiting.is_none() || noted.elapsed() >= NOTE_EVERY {
                    noted = Instant::now();
                    on_note(&format!(
                        "dartq: waiting in line ({ahead} ahead, first come first served, {} so far); \
                         held by {}. {}",
                        span(started.elapsed()),
                        describe(&snapshot),
                        advice(&snapshot, false)
                    ));
                }
                waiting = Some(waiting.unwrap_or(Shortfall::Count {
                    running: snapshot.iter().filter(|holder| holder.slot).count(),
                    cap: request.cap,
                }));
            }
        }
        drop(gate.0.unlock());
        if stop() {
            return Err(Error::Stopped);
        }
        if Instant::now() + POLL > deadline {
            let holders: Vec<Holder> = scan(dir).into_iter().map(|(_, holder)| holder).collect();
            return Err(Error::Timeout {
                what: waiting.map_or("host memory", Shortfall::resource),
                holders: describe(&holders),
            });
        }
        std::thread::sleep(POLL);
    }
}

/// A slot waiter's place in line: `w-<seq>-<rand>.lock`, locked by its
/// waiter until admitted or gone. Served by seq, then rand; an unlocked
/// ticket is a dead waiter's and is skipped and removed.
#[derive(Debug)]
struct Ticket {
    path: PathBuf,
    seq: u64,
    rand: u64,
    _file: File,
}

impl Ticket {
    /// Joins the line under the gate lock: one past the highest seq.
    fn join(dir: &Path) -> io::Result<Self> {
        let seq = Self::all(dir)
            .iter()
            .map(|(seq, _, _)| *seq)
            .max()
            .unwrap_or(0)
            + 1;
        let rand = crate::run_queue::random_u64();
        let path = dir.join(format!("w-{seq}-{rand}.lock"));
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?;
        file.lock()?;
        Ok(Self {
            path,
            seq,
            rand,
            _file: file,
        })
    }

    fn all(dir: &Path) -> Vec<(u64, u64, PathBuf)> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let (seq, rand) = name
                    .to_str()?
                    .strip_prefix("w-")?
                    .strip_suffix(".lock")?
                    .split_once('-')?;
                Some((seq.parse().ok()?, rand.parse().ok()?, entry.path()))
            })
            .collect()
    }

    /// The live waiters ahead of this one; dead tickets are removed.
    fn ahead(&self, dir: &Path) -> usize {
        Self::all(dir)
            .into_iter()
            .filter(|(seq, rand, _)| (*seq, *rand) < (self.seq, self.rand))
            .filter(|(_, _, path)| {
                let live = File::open(path).is_ok_and(|file| !try_lock(&file).unwrap_or(true));
                if !live {
                    let _ = fs::remove_file(path);
                }
                live
            })
            .count()
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Writes and locks this process's holder file. It is written and locked
/// under a temporary name and renamed into place, so no scan ever sees a
/// holder file that is not yet locked (and would take it for a dead one).
fn hold(dir: &Path, request: &Request, bytes: u64) -> io::Result<Lease> {
    let name = format!(
        "h-{}-{:016x}.json",
        std::process::id(),
        crate::run_queue::random_u64()
    );
    let temp = dir.join(format!(".{name}"));
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&temp)?;
    file.lock()?;
    let mut lease = Lease {
        path: temp,
        file,
        record: Record {
            face: request.face,
            label: request.label.clone(),
            bytes,
            pid: request.pid,
            release: request.release.clone(),
            slot: request.slot,
            cap: request.cap,
            sized: request.sized,
            owner: std::process::id(),
            since: unix_secs(SystemTime::now()),
        },
        dir: dir.to_path_buf(),
    };
    lease.write();
    let path = dir.join(name);
    fs::rename(&lease.path, &path)?;
    lease.path = path;
    if lease.record.slot {
        register(&lease.path);
    }
    Ok(lease)
}

/// Releases the resident behind `path`: SIGTERM to its pid while its busy
/// lock is held by this process, so a request reaching it meanwhile waits
/// on the lock and dies with it (its client falls back). `false` when the
/// holder turned busy or its record is unreadable.
fn release_holder(path: &Path) -> bool {
    let Some(release) = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
        .and_then(|record| record.release)
    else {
        return false;
    };
    let Some(_busy) = File::open(&release.busy)
        .ok()
        .filter(|busy| try_lock(busy).unwrap_or(false))
        .map(Locked)
    else {
        return false;
    };
    let Ok(pid) = libc::pid_t::try_from(release.pid) else {
        return false;
    };
    if pid <= 1 || !crate::proc::alive(release.pid) {
        return false;
    }
    // SAFETY: SIGTERM to the pid a live holder recorded for itself; its
    // handler shuts its own tree down.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    true
}

#[expect(
    clippy::cast_precision_loss,
    reason = "display-only GB formatting; precision loss at u64 scale is irrelevant"
)]
fn gib(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / f64::from(1u32 << 30))
}

/// How long ago `since` (seconds since the epoch) was ([`span`]).
fn age(since: u64) -> String {
    span(Duration::from_secs(
        unix_secs(SystemTime::now()).saturating_sub(since),
    ))
}

/// A duration as `1h02m`, `4m05s` or `12s`.
fn span(duration: Duration) -> String {
    let secs = duration.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// What the user can do about a wait: on a memory wait, close the
/// heaviest programs outside dartq's holders; on any, skip the gate.
fn advice(holders: &[Holder], memory: bool) -> String {
    if !memory {
        return "Rerun with --no-queue to skip the gate".into();
    }
    let skip: Vec<u32> = holders
        .iter()
        .map(|holder| holder.owner)
        .chain([std::process::id()])
        .collect();
    let heavy: Vec<String> = crate::proc::heaviest(3, &skip)
        .into_iter()
        .map(|(name, count, bytes)| match count {
            1 => format!("{name} {}", gib(bytes)),
            _ => format!("{name} ×{count} {}", gib(bytes)),
        })
        .collect();
    let close = if heavy.is_empty() {
        String::new()
    } else {
        format!(
            "To free memory, quit what you do not need (largest now: {}), or ",
            heavy.join(", ")
        )
    };
    let rerun = if close.is_empty() { "Rerun" } else { "rerun" };
    format!("{close}{rerun} with --no-queue to skip the gate (at the risk of swapping)")
}

/// The holders for a note: face, worktree, pid, how long it has run and
/// what it counts, largest first.
fn describe(holders: &[Holder]) -> String {
    if holders.is_empty() {
        return "nothing dartq holds; the host itself is short".into();
    }
    let mut sorted: Vec<&Holder> = holders.iter().collect();
    sorted.sort_by_key(|holder| std::cmp::Reverse(holder.counted()));
    sorted
        .iter()
        .map(|holder| {
            format!(
                "{} {} (pid {}, for {}, {})",
                holder.face.noun(),
                holder.label,
                holder.owner,
                age(holder.since),
                gib(holder.counted())
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------
// Idle-pressure eviction (G1): one shared policy every resident face uses —
// the session daemon and every analyzer-host daemon run the same monitor so
// a memory-tight host sheds idle heavy holders before the machine freezes.
// ---------------------------------------------------------------------------

/// How often an idle resident samples host memory — a caller's event-loop
/// wake bound (the daemon's recv timeout takes `min(PRESSURE_TICK, …)` so
/// the monitor never sleeps past its cadence).
pub const PRESSURE_TICK: Duration = Duration::from_secs(2);
const PRESSURE_SAMPLE: Duration = PRESSURE_TICK;
/// How long the available figure must stay under the reserve before idle
/// residents go. A cold analysis's spawn burst, a browser's tab restore
/// or an IDE's indexing dips under it for seconds and comes back, and
/// shedding a warm resident on such a dip turns the next ask for its key
/// into a cold start (#4266) — the old two-sample debounce shed within
/// 4 s. Thirty seconds of shortfall on an idle machine is the host's
/// state, not a burst.
const PRESSURE_SUSTAIN: Duration = Duration::from_secs(30);
/// How long warn (or a shortfall) must last before a standby goes: two
/// samples, so one blip never sheds it.
const STANDBY_SUSTAIN: Duration = PRESSURE_SAMPLE;
/// An idle resident is evictable only after this much silence — an
/// eviction must never cut a daemon whose next request is mid-flight.
const PRESSURE_UNUSED: Duration = Duration::from_secs(10);

/// One resident's pressure monitor: one host sample per tick, and the
/// verdicts its daemon acts on ([`Pressure::tick`],
/// [`Pressure::idle_window`], [`Pressure::sheds_standby`]).
#[derive(Default)]
pub struct Pressure {
    next_sample: Option<Instant>,
    /// Since when the available figure is under the reserve.
    short_since: Option<Instant>,
    /// Since when the host reads warn or worse, or short.
    pressed_since: Option<Instant>,
    /// When the last sample was taken.
    sampled: Option<Instant>,
    /// Whether the last sample read warn or worse, or the available figure
    /// under twice the reserve.
    tight: bool,
}

impl Pressure {
    /// Clears the arms when this resident went busy — a daemon
    /// mid-request neither evicts nor is evicted.
    pub fn reset(&mut self) {
        self.next_sample = None;
        self.short_since = None;
        self.pressed_since = None;
    }

    /// The monitor's one tick. On cadence (`PRESSURE_SAMPLE`) it takes
    /// one host sample ([`crate::memory::sample`]) and acts by severity:
    ///
    /// * **Warn** (the kernel's level, a swap storm, PSI) is the steady
    ///   state of a busy Mac — it reads warn with gigabytes clean, and
    ///   shedding there only trades warm answers for cold starts (#4266,
    ///   #4269). It releases no resident: admission serializes heavy jobs
    ///   (`decide`), the standby goes ([`Pressure::sheds_standby`]), and
    ///   the idle window shortens ([`Pressure::idle_window`]).
    /// * **Short** — the available figure under the reserve
    ///   (`short_of`, the one real shortfall) — for `PRESSURE_SUSTAIN`
    ///   releases every idle resident.
    /// * **Critical** — the kernel's or PSI's, or available under
    ///   [`critical_floor`] — releases every idle resident on its first
    ///   sample (#4274).
    ///
    /// Every idle releasable resident quiet for `PRESSURE_UNUSED` goes
    /// (SIGTERM — each holder's own shutdown ladder), the caller last when
    /// `self_evictable` (an analyzer daemon in its idle loop, a session
    /// daemon hosting no client and not busy). Returns the released
    /// holders' labels for the caller's note/log.
    ///
    /// `max_percent` is the resident's configured `memory.max_percent`.
    pub fn tick(&mut self, own_pid: u32, max_percent: u8, self_evictable: bool) -> Vec<String> {
        let now = Instant::now();
        let due = self.next_sample.get_or_insert(now + PRESSURE_SAMPLE);
        if now < *due {
            return Vec::new();
        }
        *due = now + PRESSURE_SAMPLE;
        let total = total_memory();
        if total == 0 {
            return Vec::new();
        }
        let sample = crate::memory::sample();
        let figures = Figures {
            total,
            available: sample.available,
            max_percent: max_percent.clamp(1, 100),
            level: sample.level,
        };
        self.observe(
            ledger_dir().as_deref(),
            now,
            figures,
            own_pid,
            self_evictable,
        )
    }

    /// The body of [`Pressure::tick`] over one sample the caller supplies
    /// (the tests' seam): updates the verdicts and releases what the
    /// severity calls for, from `dir`'s holders.
    fn observe(
        &mut self,
        dir: Option<&Path>,
        now: Instant,
        figures: Figures,
        own_pid: u32,
        self_evictable: bool,
    ) -> Vec<String> {
        let short = short_of(figures);
        let critical = figures.level == Level::Critical
            || figures
                .available
                .is_some_and(|available| available < critical_floor(figures.total));
        self.sampled = Some(now);
        self.tight = figures.level >= Level::Warn || tight(figures);
        self.short_since = short.then(|| self.short_since.unwrap_or(now));
        self.pressed_since =
            (short || figures.level >= Level::Warn).then(|| self.pressed_since.unwrap_or(now));
        let sustained = self
            .short_since
            .is_some_and(|since| now.duration_since(since) >= PRESSURE_SUSTAIN);
        if !(critical || sustained) {
            return Vec::new();
        }
        let Some(dir) = dir else {
            return Vec::new();
        };
        let victims = idle_victims(dir, own_pid, self_evictable);
        if !victims.is_empty() {
            self.short_since = None;
        }
        victims
            .into_iter()
            .filter(|(path, _)| release_holder(path))
            .map(|(_, holder)| format!("{} {}", holder.face.noun(), holder.label))
            .collect()
    }

    /// How long an idle resident keeps its warm state: `configured` (the
    /// 15-minute default keeps answers hot) while the host is calm,
    /// [`TIGHT_IDLE`] once the last sample read warn or worse, or the
    /// available figure under twice the reserve — 4.8 GB on a 24 GB Mac,
    /// where one more cold analysis (1.3–2.5 GB measured peaks) would land
    /// inside the reserve.
    #[must_use]
    pub fn idle_window(&self, configured: Duration) -> Duration {
        if self.tight {
            configured.min(TIGHT_IDLE)
        } else {
            configured
        }
    }

    /// Whether a warm standby (a spare server no request uses yet) goes:
    /// the host read warn or worse, or short, for `STANDBY_SUSTAIN`.
    #[must_use]
    pub fn sheds_standby(&self) -> bool {
        match (self.pressed_since, self.sampled) {
            (Some(since), Some(at)) => at.duration_since(since) >= STANDBY_SUSTAIN,
            _ => false,
        }
    }
}

/// Whether the ledger's figures show a real shortfall: the available figure
/// under the reserve.
///
/// The OS's warn level is deliberately **not** part of it. The macOS
/// kernel reads warn during any large spawn burst — a page cache it can
/// reclaim — and stays there on a Mac that keeps 20 GB in swap, while
/// gigabytes are still clean; shedding a warm resident on that signal
/// protects nothing and turns every following request for the same key
/// into a cold start (#4266: five 1.3 GB residents, two released at 42-43 %
/// free, four times the 3.2 GB reserve, and the next asks for those keys
/// paid 39-53 s again).
fn short_of(figures: Figures) -> bool {
    figures
        .available
        .is_some_and(|available| available < figures.reserve())
}

// ---------------------------------------------------------------------------
// The active-growth brake (G2): admission protects the machine at the gate;
// a running job whose growth drives the host under the critical floor is the
// other half. While a resident's analysis runs it samples every second;
// `BRAKE_LOW_SAMPLES` consecutive samples under `critical_floor` with this
// holder the youngest active heavy holder yields the job: the daemon kills
// its server, books the observed peak, and the client re-queues.
// ---------------------------------------------------------------------------

/// The brake's critical floor: `max(1 GiB, 4% of physical)` — the level at
/// which a Mac starts swap-thrashing the desktop, not the ledger's
/// accounting reserve. Below it, the youngest heavy job stops growing.
#[must_use]
pub fn critical_floor(total: u64) -> u64 {
    (total / 25).max(1 << 30)
}

/// The idle window a tight host gives a resident ([`Pressure::idle_window`]).
pub const TIGHT_IDLE: Duration = Duration::from_mins(2);

/// Whether `figures` show a host too tight to keep idle residents warm for
/// long: available under twice the reserve.
fn tight(figures: Figures) -> bool {
    figures
        .available
        .is_some_and(|available| available < figures.reserve().saturating_mul(2))
}

/// Consecutive one-second low samples that arm the brake.
const BRAKE_LOW_SAMPLES: u8 = 3;
/// The machine-wide spacing between two brakes — one job per incident.
const BRAKE_COOLDOWN: Duration = Duration::from_secs(10);

/// One resident's growth-brake state. Cheap: three counters the sample
/// loop flips.
#[derive(Default)]
pub struct GrowthBrake {
    lows: u8,
}

impl GrowthBrake {
    /// Clears the arm — a finished analysis leaves no debt behind.
    pub fn reset(&mut self) {
        self.lows = 0;
    }

    /// The one-second sample: `true` when the brake fires — the host sat
    /// under [`critical_floor`] or at critical pressure
    /// ([`crate::memory::sample`]) for `BRAKE_LOW_SAMPLES` consecutive
    /// samples, `own_pid` owns the youngest active heavy holder in the
    /// ledger, and no brake fired inside `BRAKE_COOLDOWN`. A sample the
    /// OS cannot read is never low (fail-open: the budget path still
    /// bounds the tree's own RSS).
    pub fn check(&mut self, own_pid: u32) -> bool {
        let total = total_memory();
        let sample = crate::memory::sample();
        let low = total > 0
            && sample
                .available
                .is_some_and(|available| available < critical_floor(total))
            || sample.level == Level::Critical;
        if !low {
            self.lows = 0;
            return false;
        }
        self.lows = self.lows.saturating_add(1);
        if self.lows < BRAKE_LOW_SAMPLES {
            return false;
        }
        let Some(dir) = ledger_dir() else {
            return false;
        };
        if under_brake_cooldown(&dir) {
            return false;
        }
        // The youngest active heavy holder brakes — the oldest one
        // closest to done keeps running; a job not running (an idle
        // releasable) is the pressure monitor's victim, not the brake's.
        let youngest = scan(&dir)
            .into_iter()
            .filter(|(_, holder)| holder.slot && holder.idle != Some(true))
            .max_by_key(|(_, holder)| holder.since);
        let Some((_, holder)) = youngest else {
            return false;
        };
        if holder.owner != own_pid {
            self.lows = BRAKE_LOW_SAMPLES - 1;
            return false;
        }
        let _ = fs::write(
            dir.join("growth-brake.ts"),
            unix_secs(SystemTime::now()).to_string(),
        );
        self.lows = 0;
        true
    }
}

fn under_brake_cooldown(dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(dir.join("growth-brake.ts")) else {
        return false;
    };
    let Ok(at) = text.trim().parse::<u64>() else {
        return false;
    };
    let now = unix_secs(SystemTime::now());
    now.saturating_sub(at) < BRAKE_COOLDOWN.as_secs()
}

/// The pressure line's victims: every idle releasable that is not
/// `own_pid` ([`evictable_idle`]), then — only when the caller declared
/// itself releasable (`self_evictable`) — the caller's own idle record,
/// last, so the releases ahead of it go out before it exits.
fn idle_victims(dir: &Path, own_pid: u32, self_evictable: bool) -> Vec<(PathBuf, Holder)> {
    let mut victims = evictable_idle(dir, own_pid);
    if self_evictable {
        victims.extend(
            scan(dir)
                .into_iter()
                .filter(|(_, holder)| holder.owner == own_pid && holder.idle == Some(true)),
        );
    }
    victims
}

/// The idle releasable ledger holders, least recently used first: a live
/// record, not `own_pid`, releasable with its busy lock free, quiet for
/// [`PRESSURE_UNUSED`] on its lease's last-use mtime.
fn evictable_idle(dir: &Path, own_pid: u32) -> Vec<(PathBuf, Holder)> {
    let mut holders: Vec<(PathBuf, Holder)> = scan(dir)
        .into_iter()
        .filter(|(_, holder)| {
            holder.owner != own_pid
                && holder.idle == Some(true)
                && unix_secs(SystemTime::now()).saturating_sub(unix_secs(holder.used))
                    >= PRESSURE_UNUSED.as_secs()
        })
        .collect();
    holders.sort_by_key(|(_, holder)| holder.used);
    holders
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const GIB: u64 = 1 << 30;

    /// A host with room for anything the tests ask: only the gate's count
    /// rules decide.
    fn roomy() -> Figures {
        Figures {
            total: 100 * GIB,
            available: None,
            max_percent: 90,
            level: Level::Normal,
        }
    }

    fn slot(face: Face, label: &str, cap: u32, sized: bool) -> Request {
        Request {
            face,
            label: label.into(),
            bytes: 1 << 20,
            pid: None,
            release: None,
            slot: true,
            cap,
            sized,
            peak_key: None,
            source_bytes: None,
        }
    }

    /// The wait bounds with `decay` and the default host bound.
    fn waits(decay: Duration) -> Waits {
        Waits {
            decay,
            host: HOST_WAIT,
        }
    }

    /// One admission in `dir`, waiting at most `wait`; the notes it wrote.
    fn admit(
        dir: &Path,
        request: Request,
        wait: Duration,
    ) -> (Result<Option<Lease>, Error>, Vec<String>) {
        let mut notes = Vec::new();
        let min = request.bytes;
        let result = acquire_in(
            dir,
            request,
            min,
            Instant::now() + wait,
            &|| false,
            |note| notes.push(note.to_owned()),
            roomy,
            waits(SIZED_WAIT_DECAY),
        );
        (result, notes)
    }

    /// An unsized slot request of `face` that re-reads `key`'s sizing
    /// while it waits.
    fn first(face: Face, label: &str, key: &str) -> Request {
        Request {
            peak_key: Some(key.into()),
            ..slot(face, label, 0, false)
        }
    }

    fn held(dir: &Path, request: Request) -> Lease {
        admit(dir, request, Duration::from_secs(5))
            .0
            .expect("admitted")
            .expect("a lease")
    }

    fn holder(lease: u64, used: u64, idle: Option<bool>) -> Holder {
        Holder {
            face: Face::AnalysisServer,
            label: "tree".into(),
            lease,
            rss: 0,
            used: UNIX_EPOCH + Duration::from_secs(used),
            idle,
            slot: false,
            cap: 0,
            sized: true,
            owner: 1,
            since: 0,
        }
    }

    fn ask(min: u64, slot: bool, cap: u32, sized: bool) -> Ask {
        Ask {
            min,
            slot,
            cap,
            sized,
            owner: 0,
        }
    }

    #[test]
    fn a_memory_shortfall_releases_idle_residents_least_recently_used_first() {
        let figures = Figures {
            total: 10 * GIB,
            available: None,
            max_percent: 90,
            level: Level::Normal,
        };
        // 9 GiB budget: 3 + 3 + 2 held, 3 wanted; one release suffices.
        let holders = [
            holder(3 * GIB, 20, Some(true)),
            holder(3 * GIB, 10, Some(true)),
            holder(2 * GIB, 5, None),
        ];
        match decide(&holders, ask(3 * GIB, false, 0, true), figures) {
            Decision::Admit { release, .. } => assert_eq!(release, [1]),
            decision @ Decision::Wait(_) => panic!("expected an admission, got {decision:?}"),
        }
        // A busy resident is never released.
        let busy = [Holder {
            slot: true,
            ..holder(8 * GIB, 0, Some(false))
        }];
        assert_eq!(
            decide(&busy, ask(2 * GIB, false, 0, true), figures),
            Decision::Wait(Shortfall::Memory)
        );
    }

    #[test]
    fn the_available_figure_bounds_the_headroom() {
        let figures = Figures {
            total: 32 * GIB,
            available: Some(4 * GIB),
            max_percent: 90,
            level: Level::Normal,
        };
        // Available 4 GiB minus the 3.2 GiB reserve leaves 0.8 GiB.
        let headroom = 4 * GIB - 32 * GIB / 10;
        assert_eq!(
            decide(&[], ask(headroom, false, 0, true), figures),
            Decision::Admit {
                release: vec![],
                headroom
            }
        );
        // Past it, a job beside a running one waits…
        let running = [Holder {
            slot: true,
            ..holder(GIB, 0, None)
        }];
        assert_eq!(
            decide(&running, ask(headroom + 1, false, 0, true), figures),
            Decision::Wait(Shortfall::Memory)
        );
        // …and a job alone runs at its least while the clean memory holds
        // it: the reserve is a crowd's cushion…
        assert_eq!(
            decide(&[], ask(headroom + 1, false, 0, true), figures),
            Decision::Admit {
                release: vec![],
                headroom: headroom + 1
            }
        );
        assert!(matches!(
            decide(&[], ask(4 * GIB, false, 0, true), figures),
            Decision::Admit { .. }
        ));
        // …but past the clean memory itself it waits on the host: starting
        // it would push the host into swap.
        assert_eq!(
            decide(&[], ask(4 * GIB + 1, false, 0, true), figures),
            Decision::Wait(Shortfall::Host { available: 4 * GIB })
        );
        // An idle resident it releases counts toward the clean memory.
        let idle = [Holder {
            rss: 2 * GIB,
            ..holder(2 * GIB, 0, Some(true))
        }];
        assert_eq!(
            decide(&idle, ask(5 * GIB, false, 0, true), figures),
            Decision::Admit {
                release: vec![0],
                headroom: 5 * GIB
            }
        );
        // The requester's own slot (a test run asking for shard memory)
        // leaves it alone.
        assert!(matches!(
            decide(
                &running,
                Ask {
                    owner: 1,
                    ..ask(headroom + 1, false, 0, true)
                },
                figures
            ),
            Decision::Admit { .. }
        ));
    }

    /// Pressure gates admission ahead of memory: at warn a slot job starts
    /// only alone, at critical nothing starts.
    #[test]
    fn pressure_serializes_at_warn_and_stops_at_critical() {
        let at = |level| Figures {
            total: 32 * GIB,
            available: None,
            max_percent: 90,
            level,
        };
        let running = [Holder {
            slot: true,
            ..holder(GIB, 0, None)
        }];
        let idle = [Holder {
            slot: true,
            ..holder(GIB, 0, Some(true))
        }];
        let job = ask(GIB, true, 0, true);
        assert!(matches!(
            decide(&running, job, at(Level::Normal)),
            Decision::Admit { .. }
        ));
        assert_eq!(
            decide(&running, job, at(Level::Warn)),
            Decision::Wait(Shortfall::Pressure(Level::Warn))
        );
        // An idle resident is no job under way.
        assert!(matches!(
            decide(&idle, job, at(Level::Warn)),
            Decision::Admit { .. }
        ));
        assert!(matches!(
            decide(&[], job, at(Level::Warn)),
            Decision::Admit { .. }
        ));
        // Memory-only asks (a running test's shard memory) pass at warn.
        assert!(matches!(
            decide(&running, ask(GIB, false, 0, true), at(Level::Warn)),
            Decision::Admit { .. }
        ));
        assert_eq!(
            decide(&[], job, at(Level::Critical)),
            Decision::Wait(Shortfall::Pressure(Level::Critical))
        );
    }

    /// The reserve keeps a floor of [`RESERVE_FLOOR`]: `90%` of a small
    /// machine would leave under 2 GiB for everything outside the ledger,
    /// which is how a host freezes. On a big machine the percent is
    /// larger and wins.
    #[test]
    fn the_reserve_never_drops_below_its_floor() {
        let at = |total: u64, max_percent: u8| Figures {
            total,
            available: None,
            max_percent,
            level: Level::Normal,
        };
        // 16 GB at 90% → percent would be 1.6 GiB; the floor binds.
        assert_eq!(at(16 * GIB, 90).reserve(), RESERVE_FLOOR);
        // 24 GB at 90% → 2.4 GiB percent beats the floor.
        assert_eq!(at(24 * GIB, 90).reserve(), 24 * GIB / 10);
        // 32 GB at 95% → 1.6 GiB → floor.
        assert_eq!(at(32 * GIB, 95).reserve(), RESERVE_FLOOR);
        // The budget still follows max_percent.
        assert_eq!(at(24 * GIB, 90).budget(), 24 * GIB * 9 / 10);
    }

    #[test]
    fn a_resident_sheds_only_on_a_real_shortfall() {
        let at = |total: u64, available: Option<u64>, max_percent: u8| Figures {
            total,
            available,
            max_percent,
            level: Level::Normal,
        };
        // #4266: 32 GB, 90% share → 3.2 GiB reserve. The kernel reported warn
        // at 42-43% free (≈13.7 GiB available) and the monitor shed a 1.3 GB
        // resident; that is four times the reserve, so nothing was short.
        assert!(!short_of(at(32 * GIB, Some(32 * GIB * 43 / 100), 90)));
        assert!(!short_of(at(32 * GIB, Some(5 * GIB), 90)));
        // Under the reserve is the one shortfall signal.
        assert!(short_of(at(32 * GIB, Some(3 * GIB), 90)));
        assert!(short_of(at(32 * GIB, Some(GIB), 90)));
        // An unreadable figure is never low (the pre-existing posture).
        assert!(!short_of(at(32 * GIB, None, 90)));
    }

    #[test]
    fn a_count_shortfall_releases_only_slot_holders() {
        let mut booking = holder(GIB, 0, Some(true));
        booking.face = Face::Debug;
        let mut resident = holder(GIB, 5, Some(true));
        resident.slot = true;
        resident.cap = 1;
        match decide(&[booking, resident], ask(GIB, true, 1, true), roomy()) {
            Decision::Admit { release, .. } => assert_eq!(release, [1]),
            decision @ Decision::Wait(_) => panic!("expected an admission, got {decision:?}"),
        }
    }

    #[test]
    fn cap_one_blocks_a_job_of_another_kind_until_the_first_exits() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let first = held(dir.path(), slot(Face::Analyze, "tree-a", 1, true));
        let (sender, receiver) = mpsc::channel();
        let path = dir.path().to_path_buf();
        let waiter = std::thread::spawn(move || {
            let outcome = admit(
                &path,
                slot(Face::Test, "tree-b", 1, true),
                Duration::from_secs(10),
            );
            sender.send(()).expect("send");
            outcome
        });
        assert!(
            receiver.recv_timeout(Duration::from_millis(800)).is_err(),
            "the test run waits while the analyze run holds the only slot"
        );
        drop(first);
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("admitted once the analyze run exited");
        let (result, notes) = waiter.join().expect("waiter");
        assert!(result.expect("admitted").is_some());
        assert!(
            notes[0].starts_with(
                "dartq: waiting for a job slot (1 of 1 running); held by analyze run tree-a (pid "
            ),
            "{notes:?}"
        );
        assert_eq!(notes.last().map(String::as_str), Some("dartq: admitted"));
    }

    #[test]
    fn cap_one_releases_an_idle_resident_of_another_worktree_before_a_test() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let busy = dir.path().join("busy.lock");
        File::create(&busy).expect("busy lock");
        let resident = held(
            dir.path(),
            Request {
                pid: Some(child.id()),
                release: Some(Releasable {
                    pid: child.id(),
                    busy,
                }),
                ..slot(Face::AnalysisServer, "other-tree", 1, true)
            },
        );
        let (result, notes) = admit(
            dir.path(),
            slot(Face::Test, "tree", 1, true),
            Duration::from_secs(5),
        );
        assert!(result.expect("admitted").is_some());
        assert!(
            notes.contains(
                &"dartq: released the idle resident analyzer of other-tree to make room".to_owned()
            ),
            "{notes:?}"
        );
        let status = child.wait().expect("the resident exits");
        assert!(!status.success(), "the resident was signalled");
        drop(resident);
    }

    #[test]
    fn the_strictest_cap_wins() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let strict = held(dir.path(), slot(Face::Analyze, "tree-a", 1, true));
        let (result, _) = admit(
            dir.path(),
            slot(Face::Test, "tree-b", 5, true),
            Duration::from_millis(600),
        );
        let error = result.expect_err("cap 1 of the holder binds the requester");
        assert!(
            error.to_string().starts_with(
                "timed out waiting for a job slot held by other dartq runs: analyze run tree-a"
            ),
            "{error}"
        );
        drop(strict);
        let _loose = held(dir.path(), slot(Face::Analyze, "tree-a", 5, true));
        let (result, _) = admit(
            dir.path(),
            slot(Face::Test, "tree-b", 1, true),
            Duration::from_millis(600),
        );
        assert!(result.is_err(), "the requester's own cap 1 binds too");
    }

    #[test]
    fn unsized_requests_run_one_at_a_time() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let _first = held(dir.path(), slot(Face::Test, "tree-a", 0, false));
        let (result, _) = admit(
            dir.path(),
            slot(Face::Build, "tree-b", 0, false),
            Duration::from_millis(600),
        );
        match result {
            Err(Error::Timeout { what, .. }) => assert_eq!(what, "the first-run slot"),
            other => panic!("expected a timeout, got {other:?}"),
        }
        let (result, _) = admit(
            dir.path(),
            slot(Face::Build, "tree-b", 0, true),
            Duration::from_secs(5),
        );
        assert!(result.expect("a sized job runs beside it").is_some());
    }

    /// A releasable resident of `face` that never measured a peak: an
    /// unsized slot holder, its pid a live `sleep` (the child to signal if
    /// it were released), and its busy lock file — held by the returned
    /// handle (a first run under way) unless `idle`.
    fn unsized_resident(
        dir: &Path,
        face: Face,
        label: &str,
        idle: bool,
    ) -> (Lease, std::process::Child, File) {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let busy = dir.join(format!("{label}.busy"));
        let lock = File::create(&busy).expect("busy lock");
        if !idle {
            lock.lock().expect("hold the busy lock");
        }
        let lease = held(
            dir,
            Request {
                pid: Some(child.id()),
                release: Some(Releasable {
                    pid: child.id(),
                    busy,
                }),
                ..slot(face, label, 0, false)
            },
        );
        (lease, child, lock)
    }

    /// The first-run slot only waits: a busy unsized resident is a first
    /// run under way, never released to make room for another one.
    #[test]
    fn a_first_run_wait_never_releases_a_resident() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let (resident, mut child, _busy) =
            unsized_resident(dir.path(), Face::AnalysisServer, "wt1", false);
        let (result, notes) = admit(
            dir.path(),
            slot(Face::Analyze, "wt2", 0, false),
            Duration::from_millis(600),
        );
        match result {
            Err(Error::Timeout { what, .. }) => assert_eq!(what, "the first-run slot"),
            other => panic!("expected a first-run wait, got {other:?}"),
        }
        assert!(
            !notes.iter().any(|note| note.contains("released")),
            "no one is released for the first-run slot: {notes:?}"
        );
        assert!(
            child.try_wait().expect("child").is_none(),
            "the resident lives"
        );
        drop(resident);
        let _ = child.kill();
        let _ = child.wait();
    }

    /// An idle unsized resident (no peak, busy lock free) has no first run
    /// under way: another first run is admitted beside it at once, and the
    /// resident is not released.
    #[test]
    fn an_idle_unsized_resident_leaves_the_first_run_slot_free() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let (resident, mut child, _busy) =
            unsized_resident(dir.path(), Face::AnalysisServer, "wt1", true);
        let started = Instant::now();
        let (result, notes) = admit(
            dir.path(),
            slot(Face::Analyze, "wt2", 0, false),
            Duration::from_secs(5),
        );
        let lease = result.expect("admitted").expect("a lease");
        assert!(!lease.sized(), "admitted as a first run");
        assert!(started.elapsed() < Duration::from_secs(1), "{notes:?}");
        assert!(notes.is_empty(), "no wait and no release: {notes:?}");
        assert!(
            child.try_wait().expect("child").is_none(),
            "the resident lives"
        );
        drop(lease);
        drop(resident);
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Three worktrees' first runs at once under the default config: the
    /// second and third wait (no one is released) and are admitted as soon
    /// as the first resident records its peak; every resident stays alive
    /// and sized, and the waiters borrow the recorded peak.
    #[test]
    fn concurrent_first_runs_keep_every_resident_alive() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let (mut resident, mut child, busy) =
            unsized_resident(dir.path(), Face::AnalysisServer, "wt1", false);
        let waiter = |label: &'static str| {
            let dir = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let started = Instant::now();
                let (result, notes) = admit(
                    &dir,
                    first(Face::AnalysisServer, label, label),
                    Duration::from_secs(10),
                );
                (result, notes, started.elapsed())
            })
        };
        let second = waiter("wt2");
        let third = waiter("wt3");
        std::thread::sleep(Duration::from_millis(700));
        assert!(
            !second.is_finished() && !third.is_finished(),
            "first runs wait their turn"
        );
        resident.record_peak("wt1", 3 * GIB);
        assert!(resident.sized() && resident.holds_slot());
        drop(busy);
        for handle in [second, third] {
            let (result, notes, elapsed) = handle.join().expect("waiter");
            let lease = result.expect("admitted").expect("a lease");
            assert!(lease.sized(), "the waiter borrowed the recorded peak");
            assert_eq!(lease.bytes(), 3 * GIB);
            assert!(
                elapsed < Duration::from_secs(5),
                "admitted once the peak landed"
            );
            assert!(
                !notes.iter().any(|note| note.contains("released")),
                "no resident is released: {notes:?}"
            );
            drop(lease);
        }
        assert!(
            child.try_wait().expect("child").is_none(),
            "the first resident lives"
        );
        drop(resident);
        let _ = child.kill();
        let _ = child.wait();
    }

    /// A waiting first run re-reads its sizing on every poll: a peer peak
    /// of its face recorded during the wait admits it, sized with the
    /// peer's figure; its own key's recorded peak does the same.
    #[test]
    fn a_waiting_request_borrows_a_peak_recorded_during_its_wait() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let mut peer = held(dir.path(), slot(Face::Session, "wt1", 0, false));
        let dir_path = dir.path().to_path_buf();
        let waiting = std::thread::spawn(move || {
            admit(
                &dir_path,
                first(Face::Session, "wt2", "session:wt2"),
                Duration::from_secs(10),
            )
        });
        std::thread::sleep(Duration::from_millis(600));
        assert!(!waiting.is_finished(), "the first-run slot is taken");
        peer.record_peak("session:wt1", 2 * GIB);
        let (result, _) = waiting.join().expect("waiter");
        let lease = result.expect("admitted").expect("a lease");
        assert!(lease.sized());
        assert_eq!(lease.bytes(), 2 * GIB, "the peer's peak is borrowed");
        drop(lease);
        drop(peer);
        // Its own key's peak, recorded while it waits, sizes it the same.
        let _blocker = held(dir.path(), slot(Face::Test, "other", 0, false));
        let dir_path = dir.path().to_path_buf();
        let waiting = std::thread::spawn(move || {
            admit(
                &dir_path,
                first(Face::Analyze, "wt3", "analyze:wt3"),
                Duration::from_secs(10),
            )
        });
        std::thread::sleep(Duration::from_millis(600));
        assert!(!waiting.is_finished(), "the first-run slot is taken");
        record_peak_in(dir.path(), "analyze:wt3", Face::Analyze, GIB / 2, None);
        let (result, _) = waiting.join().expect("waiter");
        let lease = result.expect("admitted").expect("a lease");
        assert!(lease.sized());
        assert_eq!(lease.bytes(), GIB / 2, "its own recorded peak");
    }

    /// A wait born at a sticky recorded peak — the host's free band sits
    /// between the default lease and the peak — decays to the default
    /// lease once the bound passes and is admitted on the smaller ask;
    /// the wait kept its ticket and the notes tell both stories.
    #[test]
    fn a_sized_wait_decays_to_the_default_lease_and_admits() {
        let dir = tempfile::tempdir().expect("ledger dir");
        // A 24 GiB host with 4 GiB available: the reserve (2.4 GiB)
        // leaves 1.6 GiB of room — a 3 GiB peak parks, the 1 GiB
        // default lease fits.
        let tight = || Figures {
            total: 24 * GIB,
            available: Some(4 * GIB),
            max_percent: 90,
            level: Level::Normal,
        };
        let started = Instant::now();
        let mut notes = Vec::new();
        // A job of another process runs, so the waiter is not alone.
        let mut peer = hold(
            dir.path(),
            &Request {
                bytes: 1,
                ..slot(Face::Test, "peer", 0, true)
            },
            1,
        )
        .expect("peer");
        peer.record.owner = 1;
        peer.write();
        let result = acquire_in(
            dir.path(),
            Request {
                bytes: 3 * GIB,
                ..slot(Face::AnalysisServer, "tree", 0, true)
            },
            3 * GIB,
            Instant::now() + Duration::from_secs(10),
            &|| false,
            |note| notes.push(note.to_owned()),
            tight,
            waits(Duration::from_millis(300)),
        );
        let lease = result.expect("decayed and admitted").expect("a lease");
        assert_eq!(lease.bytes(), DEFAULT_LEASE, "the decayed ask");
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "the decay waits out its bound"
        );
        assert!(
            notes
                .iter()
                .any(|note| note.starts_with("dartq: waiting for host memory")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|note| note.contains("re-sizing the ask to the")),
            "{notes:?}"
        );
    }

    /// The full ask never decays while it is admissible: decay touches
    /// only a waiter the ledger itself turned away, and a bound of zero
    /// does not pre-shrink a request that fits.
    #[test]
    fn a_sized_request_that_fits_never_decays() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let mut notes = Vec::new();
        let result = acquire_in(
            dir.path(),
            Request {
                bytes: 3 * GIB,
                ..slot(Face::AnalysisServer, "tree", 0, true)
            },
            3 * GIB,
            Instant::now() + Duration::from_secs(5),
            &|| false,
            |note| notes.push(note.to_owned()),
            roomy,
            waits(Duration::ZERO),
        );
        let lease = result.expect("admitted at once").expect("a lease");
        assert_eq!(lease.bytes(), 3 * GIB, "the full ask");
        assert!(notes.is_empty(), "no wait, no decay: {notes:?}");
    }

    /// An unsized waiter never decays: it already carries the default
    /// lease, and the first-run slot is not the ask's size — however long
    /// it waits, it is not admitted until the first run ends.
    #[test]
    fn an_unsized_wait_never_decays_past_the_first_run_slot() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let (_resident, mut child, _busy) =
            unsized_resident(dir.path(), Face::AnalysisServer, "wt1", false);
        let mut notes = Vec::new();
        let result = acquire_in(
            dir.path(),
            slot(Face::Analyze, "wt2", 0, false),
            DEFAULT_LEASE,
            Instant::now() + Duration::from_millis(800),
            &|| false,
            |note| notes.push(note.to_owned()),
            roomy,
            waits(Duration::from_millis(100)),
        );
        match result {
            Err(Error::Timeout { what, .. }) => assert_eq!(what, "the first-run slot"),
            other => panic!("expected a first-run timeout, got {other:?}"),
        }
        assert!(
            !notes.iter().any(|note| note.contains("re-sizing")),
            "nothing decays for the first-run slot: {notes:?}"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    /// With no live peer, a peak recorded under another key sizes a
    /// request of the same face (the largest such), and only of that face.
    #[test]
    fn a_recorded_peak_of_the_face_under_another_key_sizes_a_request() {
        let dir = tempfile::tempdir().expect("ledger dir");
        record_peak_in(dir.path(), "session:wt1", Face::Session, 2 * GIB, None);
        record_peak_in(dir.path(), "session:wt2", Face::Session, 3 * GIB, None);
        record_peak_in(dir.path(), "build:wt1", Face::Build, 7 * GIB, None);
        assert_eq!(
            sized_in(dir.path(), Some("session:wt3"), Face::Session, &[], None),
            Some(3 * GIB),
            "the largest recorded peak of the face"
        );
        assert_eq!(
            sized_in(dir.path(), Some("test:wt3"), Face::Test, &[], None),
            None
        );
        let lease = held(dir.path(), first(Face::Session, "wt3", "session:wt3"));
        assert!(lease.sized(), "admitted sized");
        assert_eq!(lease.bytes(), 3 * GIB);
    }

    /// Recording a peak sizes the holder's own record at once, keeping the
    /// larger of its lease and the peak.
    #[test]
    fn recording_a_peak_sizes_the_lease_record() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let mut lease = held(dir.path(), slot(Face::AnalysisServer, "wt", 0, false));
        assert!(!lease.sized());
        lease.record_peak("wt", 1 << 10);
        let record: Record =
            serde_json::from_slice(&fs::read(&lease.path).expect("record")).expect("json");
        assert!(record.sized, "the record is sized");
        assert_eq!(record.bytes, 1 << 20, "max(lease, peak)");
        assert_eq!(peak_in(dir.path(), "wt"), Some(1 << 10));
        lease.record_peak("wt", 3 << 20);
        let record: Record =
            serde_json::from_slice(&fs::read(&lease.path).expect("record")).expect("json");
        assert_eq!(record.bytes, 3 << 20, "a larger peak grows the booking");
    }

    #[test]
    fn a_debug_booking_never_holds_a_slot() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let booking = hold(
            dir.path(),
            &Request {
                slot: false,
                ..slot(Face::Debug, "app", 1, true)
            },
            GIB,
        )
        .expect("booked");
        assert!(!booking.holds_slot());
        let started = Instant::now();
        let (result, notes) = admit(
            dir.path(),
            slot(Face::Test, "tree", 1, true),
            Duration::from_secs(5),
        );
        assert!(result.expect("admitted").is_some());
        assert!(started.elapsed() < Duration::from_secs(1), "{notes:?}");
        assert!(notes.is_empty(), "{notes:?}");
    }

    /// One slot take for `lease`, waiting at most `wait`; the notes it
    /// wrote.
    fn take(lease: &mut Lease, wait: Duration) -> (Result<(), Error>, Vec<String>) {
        let mut notes = Vec::new();
        let result = lease.take_slot_with(
            Instant::now() + wait,
            &|| false,
            |note| notes.push(note.to_owned()),
            roomy,
            waits(SIZED_WAIT_DECAY),
        );
        (result, notes)
    }

    /// An idle sized resident of `label` under cap 1 leasing `bytes`: its
    /// pid a live `sleep` (the child a release signals), its busy lock
    /// (returned) free, its slot given up.
    fn idle_resident(dir: &Path, label: &str, bytes: u64) -> (Lease, std::process::Child, File) {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let busy = dir.join(format!("{label}.busy"));
        let lock = File::create(&busy).expect("busy lock");
        let mut lease = held(
            dir,
            Request {
                bytes,
                pid: Some(child.id()),
                release: Some(Releasable {
                    pid: child.id(),
                    busy,
                }),
                ..slot(Face::AnalysisServer, label, 1, true)
            },
        );
        lease.leave_slot();
        (lease, child, lock)
    }

    /// Idle residents hold memory only: two of them live beside a running
    /// job under cap 1, none released, while the cap still holds a second
    /// job back.
    #[test]
    fn two_idle_residents_live_beside_a_running_job_under_cap_one() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let (first, mut first_child, _) = idle_resident(dir.path(), "wt1", 1 << 20);
        let (second, mut second_child, _) = idle_resident(dir.path(), "wt2", 1 << 20);
        let (result, notes) = admit(
            dir.path(),
            slot(Face::Test, "wt3", 1, true),
            Duration::from_secs(5),
        );
        let run = result.expect("admitted").expect("a lease");
        assert!(run.holds_slot());
        assert!(
            notes.is_empty(),
            "admitted at once, no one released: {notes:?}"
        );
        let (result, _) = admit(
            dir.path(),
            slot(Face::Build, "wt4", 1, true),
            Duration::from_millis(600),
        );
        match result {
            Err(Error::Timeout { what, .. }) => assert_eq!(what, "a job slot"),
            other => panic!("expected a count wait, got {other:?}"),
        }
        for child in [&mut first_child, &mut second_child] {
            assert!(
                child.try_wait().expect("child").is_none(),
                "the resident lives"
            );
            let _ = child.kill();
            let _ = child.wait();
        }
        drop((first, second, run));
    }

    /// A resident turning busy takes a slot in line: it waits while the
    /// only slot runs a job, and takes it once that job ends.
    #[test]
    fn an_idle_resident_turning_busy_waits_in_line_for_a_slot() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let (mut resident, mut child, busy) = idle_resident(dir.path(), "wt1", 1 << 20);
        assert!(!resident.holds_slot());
        // Turning busy: the busy lock is held before the slot is asked for.
        busy.lock().expect("hold the busy lock");
        let run = held(dir.path(), slot(Face::Test, "wt2", 1, true));
        let (sender, receiver) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let outcome = take(&mut resident, Duration::from_secs(10));
            sender.send(()).expect("send");
            (resident, outcome)
        });
        assert!(
            receiver.recv_timeout(Duration::from_millis(800)).is_err(),
            "the resident waits while the test run holds the only slot"
        );
        drop(run);
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("the slot is taken once the run ended");
        let (resident, (result, notes)) = waiter.join().expect("waiter");
        result.expect("a slot");
        assert!(resident.holds_slot());
        assert!(
            notes[0].starts_with(
                "dartq: waiting for a job slot (1 of 1 running); held by test run wt2 (pid "
            ),
            "{notes:?}"
        );
        assert_eq!(notes.last().map(String::as_str), Some("dartq: admitted"));
        // While it runs, the cap holds the next job back.
        let (result, _) = admit(
            dir.path(),
            slot(Face::Build, "wt3", 1, true),
            Duration::from_millis(600),
        );
        assert!(result.is_err(), "the busy resident fills the cap");
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Slotless idle residents still answer to memory: a shortfall
    /// releases one.
    #[test]
    fn a_memory_shortfall_still_releases_a_slotless_idle_resident() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let (resident, mut child, _busy) = idle_resident(dir.path(), "wt1", 6 * GIB);
        let mut notes = Vec::new();
        let tight = || Figures {
            total: 10 * GIB,
            ..roomy()
        };
        let result = acquire_in(
            dir.path(),
            Request {
                bytes: 4 * GIB,
                ..slot(Face::Test, "wt2", 1, true)
            },
            4 * GIB,
            Instant::now() + Duration::from_secs(5),
            &|| false,
            |note| notes.push(note.to_owned()),
            tight,
            waits(SIZED_WAIT_DECAY),
        );
        assert!(result.expect("admitted").is_some());
        assert!(
            notes.contains(
                &"dartq: released the idle resident analyzer of wt1 to make room".to_owned()
            ),
            "{notes:?}"
        );
        let status = child.wait().expect("the resident exits");
        assert!(!status.success(), "the resident was signalled");
        drop(resident);
    }

    #[test]
    fn a_request_past_the_budget_runs_alone_with_the_whole_budget() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let request = Request {
            bytes: 200 * GIB,
            ..slot(Face::Build, "tree", 0, true)
        };
        let lease = acquire_in(
            dir.path(),
            request,
            200 * GIB,
            Instant::now() + Duration::from_secs(5),
            &|| false,
            |_| {},
            roomy,
            waits(SIZED_WAIT_DECAY),
        )
        .expect("admitted")
        .expect("a lease");
        assert_eq!(lease.bytes(), 90 * GIB);
    }

    #[test]
    fn a_dead_holder_is_reclaimed_and_reported() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let record = Record {
            face: Face::Test,
            label: "gone".into(),
            bytes: 95 * GIB,
            pid: None,
            release: None,
            slot: true,
            cap: 1,
            sized: true,
            owner: 1,
            since: 1_000,
        };
        let path = dir.path().join("h-1-0000000000000000.json");
        fs::write(&path, serde_json::to_vec(&record).expect("json")).expect("holder");
        let _ = take_dead();
        let (result, notes) = admit(
            dir.path(),
            slot(Face::Test, "tree", 1, true),
            Duration::from_secs(5),
        );
        assert!(result.expect("admitted").is_some(), "{notes:?}");
        assert!(!path.exists(), "the unlocked holder file is removed");
        assert_eq!(take_dead(), Some(UNIX_EPOCH + Duration::from_secs(1_000)));
    }

    #[test]
    fn waiters_are_served_first_come_first_served() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let first = Ticket::join(dir.path()).expect("first");
        let second = Ticket::join(dir.path()).expect("second");
        assert_eq!(first.ahead(dir.path()), 0);
        assert_eq!(second.ahead(dir.path()), 1);
        drop(first);
        assert_eq!(second.ahead(dir.path()), 0);
        // An unlocked ticket is a dead waiter's: skipped and removed.
        let dead = dir.path().join("w-0-1.lock");
        File::create(&dead).expect("dead ticket");
        assert_eq!(second.ahead(dir.path()), 0);
        assert!(!dead.exists());
    }

    #[test]
    fn a_nested_request_joins_its_holders_slot() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let outer = held(dir.path(), slot(Face::Test, "tree", 1, true));
        let token = token_of(&outer.path).expect("token");
        // SAFETY: the only test of this binary that reads or writes the
        // token variable.
        unsafe { std::env::set_var(TOKEN_ENV, &token) };
        assert_eq!(env_token(dir.path()), Some(token));
        // Under cap 1 a nested request never takes a second slot: a child
        // process (holding no slot) joins through the live token checked
        // above; this process holds `outer`, so its own request books
        // memory only and is admitted at once.
        let mut request = slot(Face::Analyze, "tree", 1, true);
        if !joins(&mut request, dir.path()) {
            assert!(
                !request.slot,
                "a slot holder's own request books memory only"
            );
            let (result, _) = admit(dir.path(), request, Duration::from_millis(600));
            assert!(
                result
                    .expect("admitted at once")
                    .is_some_and(|lease| !lease.holds_slot())
            );
        }
        drop(outer);
        assert_eq!(
            env_token(dir.path()),
            None,
            "a dead holder's token is ignored"
        );
        unsafe { std::env::remove_var(TOKEN_ENV) };
    }

    /// A holder that left its slot (a session daemon hosting a debug
    /// session) shelters nothing: under cap 1 a request carrying its token
    /// takes a slot of its own at once, and the holder cannot take a slot
    /// back until that run ends. The slots this process holds are
    /// process-wide state, so the body runs alone in a child process.
    #[test]
    fn a_holder_that_left_its_slot_shelters_no_nested_request() {
        const ISOLATED_ENV: &str = "DARTQ_TEST_ISOLATED";
        let name = "ledger::tests::a_holder_that_left_its_slot_shelters_no_nested_request";
        if std::env::var_os(ISOLATED_ENV).is_none() {
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([name, "--exact", "--test-threads", "1"])
                .env(ISOLATED_ENV, "1")
                .env_remove(TOKEN_ENV)
                .output()
                .expect("run the isolated test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "isolated test {name} failed ({}):\n{stdout}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let dir = tempfile::tempdir().expect("ledger dir");
        let mut daemon = held(dir.path(), slot(Face::Session, "tree", 1, true));
        let token = token_of(&daemon.path).expect("token");
        // SAFETY: this child process runs this test alone.
        unsafe { std::env::set_var(TOKEN_ENV, &token) };
        assert_eq!(env_token(dir.path()).as_deref(), Some(token.as_str()));
        daemon.leave_slot();
        assert_eq!(
            env_token(dir.path()),
            None,
            "a slotless holder shelters nothing"
        );
        let mut request = slot(Face::Test, "tree", 1, true);
        assert!(!joins(&mut request, dir.path()), "nothing to join");
        assert!(request.slot, "the nested request still asks for a slot");
        let (result, notes) = admit(dir.path(), request, Duration::from_millis(600));
        let run = result.expect("admitted at once").expect("a lease");
        assert!(
            run.holds_slot(),
            "the nested run takes the only slot: {notes:?}"
        );
        assert!(
            take(&mut daemon, Duration::from_millis(600)).0.is_err(),
            "the slot is the run's now"
        );
        drop(run);
        take(&mut daemon, Duration::from_secs(5))
            .0
            .expect("a free slot is taken");
        assert!(daemon.holds_slot());
        assert_eq!(
            env_token(dir.path()),
            Some(token),
            "a slot holder shelters again"
        );
    }

    /// An analyzer peak that carries a comparable source size bounds an
    /// unknown job by scale-up only — a bigger project's peak is never
    /// scaled down, a smaller one's is scaled up by at most 4×.
    #[test]
    fn a_source_sized_peak_estimates_an_unknown_job_by_ratio() {
        let dir = tempfile::tempdir().expect("ledger dir");
        record_peak_in(
            dir.path(),
            "repo:small",
            Face::AnalysisServer,
            1_200_000_000,     // 1.2 GB peak
            Some(250_000_000), // on 250 MB of Dart source
        );
        // A 500 MB Dart source job: 250 MB is inside [125 MB, 2 GB], the
        // bound scales up 2x.
        assert_eq!(
            sized_in(
                dir.path(),
                Some("repo:big"),
                Face::AnalysisServer,
                &[],
                Some(500_000_000),
            ),
            Some(2_400_000_000),
            "2x of the 1.2 GB comparable peak"
        );
        // A bigger recorded peak is never scaled down: a 3 GB peak on
        // 800 MB of source bounds the 500 MB job at 3 GB, not 1.9 GB.
        record_peak_in(
            dir.path(),
            "repo:huge",
            Face::AnalysisServer,
            3_000_000_000,
            Some(800_000_000),
        );
        assert_eq!(
            sized_in(
                dir.path(),
                Some("repo:big"),
                Face::AnalysisServer,
                &[],
                Some(500_000_000),
            ),
            Some(3_000_000_000),
            "the larger bound wins, never scaled down"
        );
        // Without source bytes the estimate is the raw peak.
        assert_eq!(
            sized_in(
                dir.path(),
                Some("repo:big"),
                Face::AnalysisServer,
                &[],
                None
            ),
            Some(3_000_000_000),
            "the recorded peak itself"
        );
    }

    /// A tiny project's ratio is dominated by the analyzer's fixed base:
    /// 900 MB on 10 KB of source must never estimate a 200 MB-source
    /// job — it is outside the comparable window, so the job is unsized
    /// (the first-run slot, never a budget-blocking over-estimate).
    #[test]
    fn a_tiny_peak_never_estimates_a_large_job() {
        let dir = tempfile::tempdir().expect("ledger dir");
        record_peak_in(
            dir.path(),
            "repo:tiny",
            Face::AnalysisServer,
            900_000_000,
            Some(10_000), // 10 KB of Dart source
        );
        assert_eq!(
            sized_in(
                dir.path(),
                Some("repo:mid"),
                Face::AnalysisServer,
                &[],
                Some(200_000_000),
            ),
            None,
            "outside the comparable window — unsized, not an over-estimate"
        );
    }

    /// An estimate the host could never admit — over `total − reserve`
    /// even alone — is unsized, not a permanent gate-blocker.
    #[test]
    fn an_unadmittable_estimate_is_unsized() {
        let dir = tempfile::tempdir().expect("ledger dir");
        // A comparable peak whose bound clears the whole machine.
        record_peak_in(
            dir.path(),
            "repo:peer",
            Face::AnalysisServer,
            u64::MAX / 2,
            Some(250_000_000),
        );
        assert_eq!(
            sized_in(
                dir.path(),
                Some("repo:mid"),
                Face::AnalysisServer,
                &[],
                Some(500_000_000),
            ),
            None,
            "an estimate over total − reserve is unsized"
        );
    }

    /// An analyzer job with known source bytes but no comparable peak is
    /// unsized: the face-peak borrow under-estimates it (the base makes a
    /// big peer's peak small per byte), so it takes the first-run slot
    /// rather than a borrowed lease. The borrow still holds for jobs
    /// whose source size is unknown.
    #[test]
    fn a_sourceless_peak_sizes_by_raw_bytes() {
        let dir = tempfile::tempdir().expect("ledger dir");
        record_peak_in(dir.path(), "repo:old", Face::AnalysisServer, 2 * GIB, None);
        // Known source, no comparable peak → unsized (no borrow).
        assert_eq!(
            sized_in(
                dir.path(),
                Some("repo:new"),
                Face::AnalysisServer,
                &[],
                Some(500_000_000),
            ),
            None,
            "known source, incomparable peak — the first-run slot"
        );
        // Unknown source → the recorded peak stands in as before.
        assert_eq!(
            sized_in(
                dir.path(),
                Some("repo:new"),
                Face::AnalysisServer,
                &[],
                None
            ),
            Some(2 * GIB),
            "the largest recorded peak"
        );
    }

    /// A sibling key's own recorded peak wins over any estimate — the
    /// measured figure is never displaced by a comparable bound.
    #[test]
    fn a_sibling_peak_wins_over_the_estimate() {
        let dir = tempfile::tempdir().expect("ledger dir");
        record_peak_in(
            dir.path(),
            "repo:/common:sibling",
            Face::AnalysisServer,
            4 * GIB,
            Some(300_000_000),
        );
        record_peak_in(
            dir.path(),
            "repo:peer",
            Face::AnalysisServer,
            9 * GIB,
            Some(300_000_000),
        );
        assert_eq!(
            sized_in(
                dir.path(),
                Some("repo:/common:sibling"),
                Face::AnalysisServer,
                &[],
                Some(300_000_000),
            ),
            Some(4 * GIB),
            "the own/sibling peak, not the peer's larger bound"
        );
    }

    /// A yield's observed peak never lowers a recorded full measurement:
    /// the brake's figure is a lower bound, so `record_peak_floor` keeps
    /// the earlier peak while a normal completion still books the latest.
    #[test]
    fn a_yield_never_lowers_a_recorded_peak() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let key = "repo:yield";
        record_peak_in(dir.path(), key, Face::AnalysisServer, 3 * GIB, Some(GIB));
        // A yield observed 2.2 GB: the record stays at 3 GB.
        record_peak_floor_at(dir.path(), key, Face::AnalysisServer, 2_200_000_000, GIB);
        assert_eq!(peak_in(dir.path(), key), Some(3 * GIB));
        // A later normal completion at 1.5 GB still books less.
        record_peak_in(
            dir.path(),
            key,
            Face::AnalysisServer,
            3 * GIB / 2,
            Some(GIB),
        );
        assert_eq!(peak_in(dir.path(), key), Some(3 * GIB / 2));
        // A yield above the record books the higher bound.
        record_peak_floor_at(dir.path(), key, Face::AnalysisServer, 2 * GIB, GIB);
        assert_eq!(peak_in(dir.path(), key), Some(2 * GIB));
    }

    /// `record_peak_floor` on a ledger dir (the test twin of the
    /// env-routed [`record_peak_floor`]).
    fn record_peak_floor_at(dir: &Path, key: &str, face: Face, bytes: u64, source: u64) {
        let floor = peak_in(dir, key).unwrap_or(0).max(bytes);
        record_peak_in(dir, key, face, floor, Some(source));
    }

    /// The peaks store stays bounded: recording past [`PEAK_FILES_MAX`]
    /// drops older files so `face_peak_entries` stays cheap for the
    /// 250 ms unsized-waiter scan.
    #[test]
    fn the_peaks_store_is_capped() {
        let dir = tempfile::tempdir().expect("ledger dir");
        for i in 0..(PEAK_FILES_MAX + 30) {
            record_peak_in(
                dir.path(),
                &format!("repo:key{i:04}"),
                Face::AnalysisServer,
                GIB,
                Some(GIB),
            );
        }
        let count = fs::read_dir(dir.path().join("peaks"))
            .expect("peaks dir")
            .flatten()
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .count();
        assert_eq!(count, PEAK_FILES_MAX, "the store is capped");
    }

    /// A live holder record on disk: the file locked (the kernel's
    /// liveness), the JSON the scan reads. `owner`/`since`/`used`-mtime
    /// are injected so tests control identities the `hold()` path would
    /// stamp uniformly (one process, one second).
    fn live_record(
        dir: &Path,
        name: &str,
        owner: u32,
        since: u64,
        idle: bool,
        used: SystemTime,
    ) -> File {
        use std::os::unix::fs::FileExt as _;
        let busy = dir.join(format!("{name}.busy"));
        let busy_file = File::create(&busy).expect("busy lock");
        if !idle {
            busy_file.lock().expect("hold busy");
        }
        let path = dir.join(format!("h-{owner}-{name}.json"));
        let record = Record {
            face: Face::AnalysisServer,
            label: name.into(),
            bytes: 1 << 20,
            pid: None,
            release: Some(Releasable { pid: owner, busy }),
            slot: true,
            cap: 0,
            sized: true,
            owner,
            since,
        };
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            .open(&path)
            .expect("holder file");
        file.lock().expect("live holder lock");
        file.write_all_at(serde_json::to_vec(&record).expect("json").as_slice(), 0)
            .expect("record");
        file.set_modified(used).expect("mtime");
        // The busy_file must outlive the scan: return both.
        std::mem::forget(busy_file);
        file
    }

    /// The growth brake's election: only an *active* slot holder is the
    /// youngest heavy holder — an idle releasable (the pressure monitor's
    /// victim) is not, and the oldest running job never yields to the
    /// youngest's brake.
    #[test]
    fn the_brake_only_fires_for_the_youngest_active_holder() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let now = SystemTime::now();
        let secs = |ago: u64| unix_secs(now) - ago;
        // Active running jobs (busy locks held): `older` then `younger`.
        // `idle` is a releasable with a free busy lock — never active.
        let _old = live_record(dir.path(), "older", 101, secs(300), false, now);
        let _idle = live_record(dir.path(), "idle", 102, secs(200), true, now);
        let _young = live_record(dir.path(), "younger", 103, secs(100), false, now);
        let active: Vec<Holder> = scan(dir.path())
            .into_iter()
            .map(|(_, holder)| holder)
            .filter(|holder| holder.slot && holder.idle != Some(true))
            .collect();
        let youngest = active
            .iter()
            .max_by_key(|holder| holder.since)
            .expect("an active holder");
        assert_eq!(youngest.label, "younger", "the youngest active holder");
        let mut labels: Vec<&str> = active.iter().map(|holder| holder.label.as_str()).collect();
        labels.sort_unstable();
        assert_eq!(
            labels,
            ["older", "younger"],
            "an idle releasable is never an active holder"
        );
    }

    /// The brake's critical floor: `4%` of physical, never under 1 GiB —
    /// a 64 GB machine floors at 2.56 GiB, a 16 GB machine at 1 GiB.
    #[test]
    fn the_critical_floor_scales_with_physical_memory() {
        assert_eq!(critical_floor(16 * GIB), GIB, "16 GB → the 1 GiB floor");
        assert_eq!(critical_floor(24 * GIB), GIB, "24 GB → the 1 GiB floor");
        assert_eq!(critical_floor(64 * GIB), 64 * GIB / 25, "64 GB → 4%");
        assert_eq!(critical_floor(0), GIB, "a blind host still floors");
    }

    /// The idle window tightens under twice the reserve: 4.8 GiB on a
    /// 24 GiB host at 90 %.
    #[test]
    fn a_tight_host_is_under_twice_the_reserve() {
        let at = |available| Figures {
            total: 24 * GIB,
            available,
            max_percent: 90,
            level: Level::Normal,
        };
        assert!(tight(at(Some(4 * GIB))));
        assert!(!tight(at(Some(5 * GIB))));
        assert!(!tight(at(None)), "an unreadable figure is never tight");
    }

    /// The shared pressure monitor's victim choice over the ledger: a
    /// live, idle, quiet-enough releasable of ANOTHER owner is the LRU
    /// victim — never this daemon's own record, never a busy holder,
    /// never one too fresh.
    #[test]
    fn the_pressure_victim_is_the_lru_idle_releasable() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let now = SystemTime::now();
        let secs = |ago: u64| unix_secs(now) - ago;
        let old = now - PRESSURE_UNUSED - Duration::from_secs(20);
        let _own = live_record(dir.path(), "own", 201, secs(300), true, old);
        let _lru = live_record(dir.path(), "lru", 202, secs(400), true, old);
        let _fresh = live_record(dir.path(), "fresh", 203, secs(100), true, now);
        let _busy = live_record(dir.path(), "busy", 204, secs(500), false, old);
        let victims = evictable_idle(dir.path(), 201);
        let labels: Vec<&str> = victims
            .iter()
            .map(|(_, holder)| holder.label.as_str())
            .collect();
        assert_eq!(labels, ["lru"], "the LRU idle releasable only: {labels:?}");
    }

    /// The pressure line's victims: every quiet idle releasable of
    /// another owner, then the caller's own idle record — only when it
    /// declared itself releasable, and last.
    #[test]
    fn pressure_victims_are_every_idle_resident_self_last() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let now = SystemTime::now();
        let secs = |ago: u64| unix_secs(now) - ago;
        let old = now - PRESSURE_UNUSED - Duration::from_secs(20);
        let _own = live_record(dir.path(), "own", 301, secs(300), true, old);
        let _a = live_record(dir.path(), "a", 302, secs(300), true, old);
        let _b = live_record(dir.path(), "b", 303, secs(300), true, old);
        let _busy = live_record(dir.path(), "busy", 304, secs(300), false, old);
        let labels = |victims: Vec<(PathBuf, Holder)>| {
            victims
                .into_iter()
                .map(|(_, holder)| holder.label)
                .collect::<Vec<_>>()
        };
        let mut others = labels(idle_victims(dir.path(), 301, false));
        others.sort_unstable();
        assert_eq!(others, ["a", "b"], "a non-releasable self stays");
        let all = labels(idle_victims(dir.path(), 301, true));
        assert_eq!(all.len(), 3);
        assert_eq!(all.last().map(String::as_str), Some("own"), "self last");
    }

    /// A 32 GiB host at 90 %: a 3.2 GiB reserve, a 1.28 GiB critical floor.
    fn host(available: u64, level: Level) -> Figures {
        Figures {
            total: 32 * GIB,
            available: Some(available),
            max_percent: 90,
            level,
        }
    }

    /// Two quiet idle residents of other owners, as `sleep` processes.
    fn idle_peers(dir: &Path) -> (Vec<std::process::Child>, Vec<File>) {
        let now = SystemTime::now();
        let old = now - PRESSURE_UNUSED - Duration::from_secs(20);
        let peers: Vec<_> = (0..2)
            .map(|_| {
                std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .expect("sleep")
            })
            .collect();
        let records = peers
            .iter()
            .enumerate()
            .map(|(index, peer)| {
                live_record(
                    dir,
                    &format!("peer{index}"),
                    peer.id(),
                    unix_secs(now),
                    true,
                    old,
                )
            })
            .collect();
        (peers, records)
    }

    /// Warn — the steady state of a busy Mac, 20 GB in swap — releases no
    /// resident however long it lasts: it sheds the standby after two
    /// samples and shortens the idle window, nothing more.
    #[test]
    fn warn_releases_no_resident() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let (mut peers, _records) = idle_peers(dir.path());
        let mut pressure = Pressure::default();
        let start = Instant::now();
        for second in (0..120).step_by(2) {
            let at = start + Duration::from_secs(second);
            assert!(
                pressure
                    .observe(Some(dir.path()), at, host(8 * GIB, Level::Warn), 1, true)
                    .is_empty(),
                "warn released a resident at {second}s"
            );
            assert_eq!(pressure.sheds_standby(), second >= 2, "at {second}s");
        }
        assert_eq!(
            pressure.idle_window(Duration::from_mins(15)),
            TIGHT_IDLE,
            "warn shortens the idle window"
        );
        // A calm sample clears both verdicts.
        pressure.observe(
            Some(dir.path()),
            start,
            host(8 * GIB, Level::Normal),
            1,
            true,
        );
        assert!(!pressure.sheds_standby());
        assert_eq!(
            pressure.idle_window(Duration::from_mins(15)),
            Duration::from_mins(15)
        );
        for peer in &mut peers {
            assert!(peer.try_wait().expect("try_wait").is_none(), "alive");
            let _ = peer.kill();
            let _ = peer.wait();
        }
    }

    /// A shortfall releases every idle resident only once it has lasted
    /// [`PRESSURE_SUSTAIN`] — the caller last when it is releasable — and
    /// a calm sample in between restarts the clock (the old two-sample
    /// debounce shed within 4 s).
    #[test]
    fn a_sustained_shortfall_releases_every_idle_resident() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let (mut peers, _records) = idle_peers(dir.path());
        let (own, mut own_child, _busy) =
            unsized_resident(dir.path(), Face::AnalysisServer, "self-tree", true);
        let me = std::process::id();
        let mut pressure = Pressure::default();
        let start = Instant::now();
        let short = host(3 * GIB, Level::Normal);
        let observe = |pressure: &mut Pressure, secs: u64, figures| {
            pressure.observe(
                Some(dir.path()),
                start + Duration::from_secs(secs),
                figures,
                me,
                true,
            )
        };
        assert_eq!(observe(&mut pressure, 0, short), [""; 0]);
        assert_eq!(observe(&mut pressure, 4, short), [""; 0], "no 4 s shed");
        assert!(pressure.sheds_standby(), "a shortfall sheds the standby");
        assert_eq!(observe(&mut pressure, 20, short), [""; 0]);
        assert_eq!(
            observe(&mut pressure, 22, host(5 * GIB, Level::Normal)),
            [""; 0],
            "a calm sample disarms"
        );
        assert_eq!(observe(&mut pressure, 24, short), [""; 0]);
        assert_eq!(
            observe(&mut pressure, 52, short),
            [""; 0],
            "the clock restarted at 24 s"
        );
        let mut released = observe(&mut pressure, 54, short);
        assert_eq!(
            released.last().map(String::as_str),
            Some("resident analyzer self-tree"),
            "self last"
        );
        released.sort_unstable();
        assert_eq!(
            released,
            [
                "resident analyzer peer0",
                "resident analyzer peer1",
                "resident analyzer self-tree"
            ]
        );
        for peer in &mut peers {
            assert!(!peer.wait().expect("peer exits").success());
        }
        assert!(!own_child.wait().expect("self exits").success());
        drop(own);
    }

    /// #4274: a critical sample — the kernel's level, or free under the
    /// critical floor — releases on its first tick, even with the
    /// available figure above the reserve; the lone idle self sheds itself.
    #[test]
    fn a_critical_sample_sheds_with_ample_available_memory() {
        for figures in [host(16 * GIB, Level::Critical), host(GIB, Level::Normal)] {
            let dir = tempfile::tempdir().expect("ledger dir");
            let (resident, mut child, _busy) =
                unsized_resident(dir.path(), Face::AnalysisServer, "self-tree", true);
            let mut pressure = Pressure::default();
            let released = pressure.observe(
                Some(dir.path()),
                Instant::now(),
                figures,
                std::process::id(),
                true,
            );
            assert_eq!(released, ["resident analyzer self-tree"], "{figures:?}");
            assert!(!child.wait().expect("the resident exits").success());
            drop(resident);
        }
    }

    /// Three estimated sibling worktrees admitted in parallel when the
    /// estimated total fits the budget — no first-run serialization.
    #[test]
    fn three_estimated_siblings_run_in_parallel() {
        let dir = tempfile::tempdir().expect("ledger dir");
        // A sibling recorded its peak: 3 GB on 300 MB of source.
        record_peak_in(
            dir.path(),
            "repo:/common:m1",
            Face::AnalysisServer,
            3 * GIB,
            Some(300_000_000),
        );
        // Three more sibling worktrees (300 MB source each → 3 GB each).
        let mut leases = Vec::new();
        for i in 0..3 {
            let mut request = slot(Face::AnalysisServer, &format!("wt{i}"), 0, false);
            request.bytes = sized_in(
                dir.path(),
                Some(&format!("repo:/common:wt{i}")),
                Face::AnalysisServer,
                &[],
                Some(300_000_000),
            )
            .expect("estimated");
            request.sized = true;
            request.source_bytes = Some(300_000_000);
            leases.push(held(dir.path(), request));
        }
        assert_eq!(
            leases.iter().filter(|lease| lease.sized()).count(),
            3,
            "all three estimated and admitted"
        );
    }

    /// A wait only the host can end — critical pressure, or a lone job
    /// short of clean memory — gives up at its bound with an
    /// [`Error::Host`] that says what it waited for and what the user can
    /// do; its first note already says when it will give up.
    #[test]
    fn a_host_wait_gives_up_at_its_bound() {
        let critical = || Figures {
            level: Level::Critical,
            ..roomy()
        };
        let short = || Figures {
            total: 32 * GIB,
            available: Some(GIB),
            max_percent: 90,
            level: Level::Normal,
        };
        for (figures, what) in [
            (&critical as &dyn Fn() -> Figures, "critical"),
            (&short, "free without swapping"),
        ] {
            let dir = tempfile::tempdir().expect("ledger dir");
            let mut notes = Vec::new();
            let started = Instant::now();
            let result = acquire_in(
                dir.path(),
                Request {
                    bytes: 2 * GIB,
                    ..slot(Face::Analyze, "wt", 0, true)
                },
                2 * GIB,
                Instant::now() + Duration::from_secs(30),
                &|| false,
                |note| notes.push(note.to_owned()),
                figures,
                Waits {
                    decay: SIZED_WAIT_DECAY,
                    host: Duration::from_millis(400),
                },
            );
            assert!(started.elapsed() < Duration::from_secs(5));
            let Err(error @ Error::Host { .. }) = result else {
                panic!("expected a host give-up, got {result:?}");
            };
            let message = error.to_string();
            assert!(host_short(&message), "{message}");
            assert!(message.contains(what), "{message}");
            assert!(message.contains("--no-queue"), "{message}");
            assert!(
                notes
                    .first()
                    .is_some_and(|note| note.contains("giving up in")),
                "{notes:?}"
            );
        }
    }

    #[test]
    fn the_cap_variable_overrides_the_config() {
        // SAFETY: the only test of this binary that touches the variable.
        unsafe { std::env::remove_var(CAP_ENV) };
        assert_eq!(cap(3), 3);
        unsafe { std::env::set_var(CAP_ENV, "1") };
        assert_eq!(cap(3), 1);
        unsafe { std::env::remove_var(CAP_ENV) };
    }

    /// A resident's booking never waits under a full cap, yet stays what a
    /// resident is: releasable while idle, and able to take a slot (in
    /// line behind the holder) for a later gated run.
    #[test]
    fn a_resident_booking_skips_the_gate_and_keeps_its_release() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let _holder = held(dir.path(), slot(Face::Test, "other", 1, true));
        let release = Releasable {
            pid: std::process::id(),
            busy: dir.path().join("busy"),
        };
        let started = Instant::now();
        let mut lease = book_in(
            dir.path(),
            Request {
                release: Some(release.clone()),
                ..slot(Face::AnalysisServer, "tree", 1, true)
            },
        )
        .expect("booked at once");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!lease.holds_slot(), "a booking holds no slot");
        assert_eq!(lease.record.release, Some(release));
        let taken = lease.take_slot_with(
            Instant::now() + Duration::from_millis(400),
            &|| false,
            |_| {},
            roomy,
            waits(SIZED_WAIT_DECAY),
        );
        assert!(
            matches!(taken, Err(Error::Timeout { .. })),
            "a later gated run still queues behind the holder: {taken:?}"
        );
    }

    /// `track` rewrites a record only under the gate lock, so an admission
    /// scan never reads it truncated and loses a running holder's slot.
    #[test]
    fn tracking_a_tree_waits_for_the_gate() {
        let dir = tempfile::tempdir().expect("ledger dir");
        let mut lease = held(dir.path(), slot(Face::AnalysisServer, "a", 1, true));
        let gate = open_gate(dir.path()).expect("gate");
        gate.lock().expect("an admission holds the gate");
        let (rewritten, rewrites) = mpsc::channel();
        let tracker = std::thread::spawn(move || {
            lease.track(4242);
            rewritten.send(()).expect("report the rewrite");
            lease
        });
        assert!(
            rewrites.recv_timeout(Duration::from_millis(300)).is_err(),
            "the record is not rewritten while an admission scans"
        );
        drop(gate);
        rewrites
            .recv_timeout(Duration::from_secs(10))
            .expect("rewritten once the gate is free");
        let lease = tracker.join().expect("tracker");
        assert_eq!(lease.record.pid, Some(4242));
    }
}
