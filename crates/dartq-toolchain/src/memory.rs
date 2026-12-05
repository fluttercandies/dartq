//! Host memory as admission sees it: the bytes the OS can hand a new job
//! without compressing or swapping anybody's working set, and the OS's own
//! pressure level, read together as one [`Sample`].
//!
//! * **Available.** macOS: free + purgeable + file-backed inactive pages,
//!   from one `host_statistics64` call. Its `free_count` already carries
//!   the speculative pages (xnu adds them; `vm_stat` subtracts them back
//!   for its "Pages free" line), and the counters do not say which inactive
//!   pages are file-backed, so `min(inactive, external)` stands in for
//!   them — an upper bound, exact when every file-backed page is inactive.
//!   Anonymous pages, active or inactive, are left out: reclaiming them
//!   goes through the compressor and swap, the work that freezes the
//!   desktop. (`kern.memorystatus_level`, the earlier figure, counts
//!   active pages too: on a 24 GB Mac with 11 GB in the compressor it
//!   read 36 % while only 3–4 GB were clean.) Linux: `MemAvailable`, or
//!   inside a cgroup v2 memory limit the room left under it (limit −
//!   usage + reclaimable file cache) when that is smaller.
//! * **Level.** macOS: `kern.memorystatus_vm_pressure_level` (2 warn,
//!   4 critical), raised to warn while the host swaps out faster than
//!   [`SWAP_STORM`]. Linux: PSI of the process's cgroup
//!   (`memory.pressure`), else of the host (`/proc/pressure/memory`):
//!   `full avg10 ≥ 10` critical, `full avg10 ≥ 2` or `some avg10 ≥ 50`
//!   warn ([`psi`]); the same swap-storm raise.
//! * **Swap rate.** The rate needs two readings a second or more apart, so
//!   every dartq process shares one window file under the ledger
//!   directory: a short-lived CLI reads the rate the residents' ticks keep
//!   fresh instead of having none.
//!
//! Both figures take an environment override ([`AVAILABLE_ENV`],
//! [`PRESSURE_ENV`]): the injected signal source for tests.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Overrides the available figure, in bytes.
pub const AVAILABLE_ENV: &str = "DARTQ_MEMORY_AVAILABLE_BYTES";
/// Overrides the pressure level: `normal`, `warn` or `critical`.
pub const PRESSURE_ENV: &str = "DARTQ_MEMORY_PRESSURE";
/// The swap-out rate that counts as a swap storm, in bytes per second:
/// 32 MiB/s sustained is the compressor overflowing to disk, not the
/// trickle of cold pages an idle Mac writes (0–1 MiB/s measured).
pub const SWAP_STORM: u64 = 32 << 20;

/// The host's memory-pressure level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Normal,
    Warn,
    Critical,
}

impl Level {
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "normal" => Some(Self::Normal),
            "warn" => Some(Self::Warn),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warn => "warn",
            Self::Critical => "critical",
        }
    }
}

/// One reading of the host: both figures from one OS query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    /// `None` when unreadable.
    pub available: Option<u64>,
    pub level: Level,
}

/// The host now: each figure's override when set, else the OS's
/// ([`Level::Normal`] where the OS has no signal).
#[must_use]
pub fn sample() -> Sample {
    let available = env_available();
    let level = env_level();
    if let (Some(_), Some(level)) = (available, level) {
        return Sample { available, level };
    }
    let os = sample_os();
    Sample {
        available: available.or(os.available),
        level: level.unwrap_or(os.level),
    }
}

/// The available figure alone ([`sample`]'s, without the level's reads).
#[must_use]
pub fn available() -> Option<u64> {
    env_available().or_else(available_os)
}

fn env_available() -> Option<u64> {
    std::env::var(AVAILABLE_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|&bytes| bytes > 0)
}

fn env_level() -> Option<Level> {
    std::env::var(PRESSURE_ENV)
        .ok()
        .and_then(|value| Level::parse(&value))
}

/// The kernel's raw pressure level on macOS (1 normal, 2 warn, 4
/// critical); `None` elsewhere or unreadable.
#[must_use]
pub fn kernel_level() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        sysctl_u32(c"kern.memorystatus_vm_pressure_level")
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// The memory limit of the process's cgroup (the tightest `memory.max` on
/// its path), in bytes; `None` outside a limited cgroup and off Linux.
#[must_use]
pub fn limit() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        cgroup::current().and_then(|group| group.limit)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The shared swap window: the reading the next rate is measured from,
/// and the last rate measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Window {
    at_ms: u64,
    swapped: u64,
    rate: Option<u64>,
    rate_at_ms: u64,
}

/// A rate needs at least this much window.
const WINDOW_MIN_MS: u64 = 1000;
/// A window or rate older than this says nothing about now: a minutes-long
/// window averages a storm away.
const WINDOW_MAX_MS: u64 = 10_000;

/// The swap-out rate at `now_ms` with `swapped` bytes out so far, given the
/// shared window: the rate and the window to store (`None`: keep it).
/// Inside [`WINDOW_MIN_MS`] the last rate stands while fresh; between the
/// bounds a new rate is measured; past [`WINDOW_MAX_MS`] (or on a counter
/// that went backwards: a reboot) the window restarts with no rate.
fn advance(window: Option<Window>, now_ms: u64, swapped: u64) -> (Option<u64>, Option<Window>) {
    let restart = Window {
        at_ms: now_ms,
        swapped,
        rate: None,
        rate_at_ms: 0,
    };
    let Some(window) = window else {
        return (None, Some(restart));
    };
    let elapsed = now_ms.wrapping_sub(window.at_ms);
    if now_ms < window.at_ms || elapsed > WINDOW_MAX_MS || swapped < window.swapped {
        return (None, Some(restart));
    }
    if elapsed < WINDOW_MIN_MS {
        let fresh = now_ms.saturating_sub(window.rate_at_ms) <= WINDOW_MAX_MS;
        return (window.rate.filter(|_| fresh), None);
    }
    let rate = (swapped - window.swapped).saturating_mul(1000) / elapsed;
    let next = Window {
        at_ms: now_ms,
        swapped,
        rate: Some(rate),
        rate_at_ms: now_ms,
    };
    (Some(rate), Some(next))
}

/// Whether the host swaps out at storm rate, `swapped` bytes out so far:
/// measured over the window every dartq process shares. `false` without a
/// ledger directory or a rate yet.
fn storm(swapped: u64) -> bool {
    let Some(path) = crate::ledger::ledger_dir().map(|dir| dir.join("swap-window.json")) else {
        return false;
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
    let window = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let (rate, next) = advance(window, now_ms, swapped);
    if let Some(next) = next {
        write_window(&path, next);
    }
    rate.is_some_and(|rate| rate >= SWAP_STORM)
}

fn write_window(path: &Path, window: Window) {
    let Some(dir) = path.parent() else {
        return;
    };
    let temp = dir.join(format!(".swap-window.{}", std::process::id()));
    if std::fs::create_dir_all(dir).is_ok()
        && std::fs::write(
            &temp,
            serde_json::to_vec(&window).expect("a window serializes"),
        )
        .is_ok()
    {
        let _ = std::fs::rename(&temp, path);
    }
}

#[cfg(target_os = "macos")]
fn sysctl_u32(name: &std::ffi::CStr) -> Option<u32> {
    let mut value: u32 = 0;
    let mut len = std::mem::size_of::<u32>();
    // SAFETY: the named sysctls are u32s; the out-pointer and length match.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(value)
}

/// This task's send right to the host port, taken once: every
/// `mach_host_self` call adds a user reference to the right, which a
/// resident sampling every two seconds would pile up for its whole life.
#[cfg(target_os = "macos")]
fn host_port() -> libc::mach_port_t {
    static HOST: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
    // SAFETY: mach_host_self has no preconditions.
    #[allow(deprecated)]
    *HOST.get_or_init(|| unsafe { libc::mach_host_self() })
}

/// `host_statistics64(HOST_VM_INFO64)` and the page size its counts are in.
#[cfg(target_os = "macos")]
fn vm_statistics() -> Option<(libc::vm_statistics64, u64)> {
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: the out-buffer is a zeroed vm_statistics64 and `count` its
    // size in natural_t words; the host port is this task's send right.
    let rc = unsafe {
        libc::host_statistics64(
            host_port(),
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast(),
            &raw mut count,
        )
    };
    // SAFETY: sysconf only reads a configuration value.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    // SAFETY: a successful call filled the struct (and it was zeroed).
    (rc == libc::KERN_SUCCESS).then(|| (unsafe { stats.assume_init() }, page))
}

/// Free (its speculative pages included) + purgeable + file-backed
/// inactive pages (`min(inactive, external)`, see the module docs).
#[cfg(target_os = "macos")]
fn clean_pages(stats: &libc::vm_statistics64) -> u64 {
    u64::from(stats.free_count)
        + u64::from(stats.purgeable_count)
        + u64::from(stats.inactive_count.min(stats.external_page_count))
}

#[cfg(target_os = "macos")]
fn available_os() -> Option<u64> {
    let (stats, page) = vm_statistics()?;
    Some(clean_pages(&stats).saturating_mul(page))
}

#[cfg(target_os = "macos")]
fn sample_os() -> Sample {
    let kernel = match kernel_level() {
        Some(4..) => Level::Critical,
        Some(2..) => Level::Warn,
        _ => Level::Normal,
    };
    let Some((stats, page)) = vm_statistics() else {
        return Sample {
            available: None,
            level: kernel,
        };
    };
    let level = if storm(stats.swapouts.saturating_mul(page)) {
        kernel.max(Level::Warn)
    } else {
        kernel
    };
    Sample {
        available: Some(clean_pages(&stats).saturating_mul(page)),
        level,
    }
}

#[cfg(target_os = "linux")]
fn meminfo_available() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kib.saturating_mul(1024))
}

#[cfg(target_os = "linux")]
fn available_os() -> Option<u64> {
    available_in(cgroup::current().as_ref())
}

#[cfg(target_os = "linux")]
fn available_in(group: Option<&cgroup::Group>) -> Option<u64> {
    let host = meminfo_available();
    match group.and_then(cgroup::Group::room) {
        Some(room) => Some(host.map_or(room, |host| host.min(room))),
        None => host,
    }
}

#[cfg(target_os = "linux")]
fn sample_os() -> Sample {
    let group = cgroup::current();
    let pressure = group
        .as_ref()
        .and_then(|group| std::fs::read_to_string(group.dir.join("memory.pressure")).ok())
        .or_else(|| std::fs::read_to_string("/proc/pressure/memory").ok());
    let psi = pressure.map_or(Level::Normal, |text| psi(&text));
    let swapped = std::fs::read_to_string("/proc/vmstat")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("pswpout "))
                .and_then(|pages| pages.trim().parse::<u64>().ok())
        });
    // SAFETY: sysconf only reads a configuration value.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    let level = if swapped.is_some_and(|pages| storm(pages.saturating_mul(page))) {
        psi.max(Level::Warn)
    } else {
        psi
    };
    Sample {
        available: available_in(group.as_ref()),
        level,
    }
}

/// The level a PSI text (`/proc/pressure/memory`, a cgroup's
/// `memory.pressure`) reads. `full` — every runnable task stalled on memory
/// at once — is the desktop-freezing signal: 10 % of the last ten seconds
/// is critical, 2 % warn. `some` (at least one task stalled) rises on any
/// busy host with a cold page cache, so it only warns past 50 %.
#[cfg(any(target_os = "linux", test))]
fn psi(text: &str) -> Level {
    let avg10 = |kind: &str| {
        text.lines()
            .find(|line| line.starts_with(kind))
            .and_then(|line| {
                line.split_whitespace()
                    .find_map(|field| field.strip_prefix("avg10="))
            })
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let full = avg10("full");
    if full >= 10.0 {
        Level::Critical
    } else if full >= 2.0 || avg10("some") >= 50.0 {
        Level::Warn
    } else {
        Level::Normal
    }
}

/// The process's cgroup v2 view: its directory, for `memory.pressure`, and
/// the tightest memory limit on its path with the usage under it.
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod cgroup {
    use std::path::{Path, PathBuf};

    const ROOT: &str = "/sys/fs/cgroup";

    pub(super) struct Group {
        pub dir: PathBuf,
        pub limit: Option<u64>,
        /// The limit's cgroup: `memory.current` and `memory.stat` there.
        limited: Option<PathBuf>,
    }

    impl Group {
        /// The room left under the limit: limit − usage + the reclaimable
        /// file cache the usage counts.
        pub fn room(&self) -> Option<u64> {
            let limit = self.limit?;
            let dir = self.limited.as_deref()?;
            let current = std::fs::read_to_string(dir.join("memory.current"))
                .ok()?
                .trim()
                .parse()
                .ok()?;
            let stat = std::fs::read_to_string(dir.join("memory.stat")).unwrap_or_default();
            Some(room(limit, current, &stat))
        }
    }

    /// The cgroup v2 path of `/proc/self/cgroup`'s text (its `0::` line).
    pub(super) fn path(text: &str) -> Option<&str> {
        text.lines().find_map(|line| line.strip_prefix("0::"))
    }

    /// A `memory.max` text as bytes; `None` for `max` (no limit).
    pub(super) fn max(text: &str) -> Option<u64> {
        text.trim().parse().ok()
    }

    pub(super) fn room(limit: u64, current: u64, stat: &str) -> u64 {
        let reclaimable = stat
            .lines()
            .find_map(|line| line.strip_prefix("inactive_file "))
            .and_then(|bytes| bytes.trim().parse::<u64>().ok())
            .unwrap_or(0);
        limit
            .saturating_sub(current)
            .saturating_add(reclaimable)
            .min(limit)
    }

    /// The process's cgroup; `None` off cgroup v2.
    pub(super) fn current() -> Option<Group> {
        let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        let relative = path(&text)?.trim().trim_start_matches('/');
        let root = Path::new(ROOT);
        let dir = root.join(relative);
        if !dir.is_dir() {
            return None;
        }
        let (mut limit, mut limited) = (None::<u64>, None);
        let mut at = dir.as_path();
        while at.starts_with(root) {
            if let Some(max) = std::fs::read_to_string(at.join("memory.max"))
                .ok()
                .and_then(|text| max(&text))
                && limit.is_none_or(|limit| max < limit)
            {
                limit = Some(max);
                limited = Some(at.to_path_buf());
            }
            let Some(parent) = at.parent() else {
                break;
            };
            at = parent;
        }
        Some(Group {
            dir,
            limit,
            limited,
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn available_os() -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sample_os() -> Sample {
    Sample {
        available: None,
        level: Level::Normal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psi_reads_full_as_the_signal_and_some_only_when_extreme() {
        let calm = "some avg10=0.12 avg60=0.10 avg300=0.05 total=1\n\
                    full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        // The old warn line: a busy host's `some` stall, `full` low.
        let busy = "some avg10=12.50 avg60=3.00 avg300=1.00 total=1\n\
                    full avg10=1.00 avg60=0.00 avg300=0.00 total=0\n";
        let warn = "some avg10=20.00 avg60=3.00 avg300=1.00 total=1\n\
                    full avg10=2.50 avg60=0.00 avg300=0.00 total=0\n";
        let thrash = "some avg10=60.00 avg60=3.00 avg300=1.00 total=1\n\
                      full avg10=1.00 avg60=0.00 avg300=0.00 total=0\n";
        let critical = "some avg10=40.00 avg60=3.00 avg300=1.00 total=1\n\
                        full avg10=12.25 avg60=0.00 avg300=0.00 total=0\n";
        assert_eq!(psi(calm), Level::Normal);
        assert_eq!(psi(busy), Level::Normal);
        assert_eq!(psi(warn), Level::Warn);
        assert_eq!(psi(thrash), Level::Warn);
        assert_eq!(psi(critical), Level::Critical);
        assert_eq!(psi(""), Level::Normal);
    }

    #[test]
    fn the_cgroup_view_reads_its_path_limit_and_room() {
        assert_eq!(
            cgroup::path("12:pids:/x\n0::/system.slice/app.service\n"),
            Some("/system.slice/app.service")
        );
        assert_eq!(cgroup::path("12:memory:/docker/abc\n"), None, "v1 only");
        assert_eq!(cgroup::max("max\n"), None);
        assert_eq!(cgroup::max("4294967296\n"), Some(4 << 30));
        let stat = "anon 1000\ninactive_file 300\nactive_file 50\n";
        assert_eq!(cgroup::room(4000, 3500, stat), 800);
        assert_eq!(cgroup::room(4000, 5000, ""), 0, "over the limit");
        assert_eq!(cgroup::room(4000, 100, "inactive_file 900\n"), 4000);
    }

    #[test]
    fn the_shared_swap_window_needs_a_second_and_goes_stale() {
        let (rate, next) = advance(None, 10_000, 0);
        assert_eq!(rate, None, "the first reading opens the window");
        let open = next.expect("stored");
        // Inside the second: no rate yet, the window stays.
        assert_eq!(advance(Some(open), 10_500, 1 << 30), (None, None));
        // Two seconds on: 64 MiB out is 32 MiB/s.
        let (rate, next) = advance(Some(open), 12_000, 64 << 20);
        assert_eq!(rate, Some(32 << 20));
        let measured = next.expect("moved");
        // A short-lived reader inside the next second reuses the rate.
        assert_eq!(
            advance(Some(measured), 12_400, 70 << 20),
            (Some(32 << 20), None)
        );
        // Past the bound the window restarts without a rate.
        let (rate, next) = advance(Some(measured), 30_000, 80 << 20);
        assert_eq!(rate, None);
        assert_eq!(next.map(|window| window.at_ms), Some(30_000));
        // A counter that went backwards (a reboot) restarts it too.
        assert_eq!(advance(Some(measured), 13_500, 0).0, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clean_pages_leave_anonymous_inactive_pages_out() {
        // SAFETY: an all-zero vm_statistics64 is a valid value.
        let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        stats.free_count = 10;
        stats.purgeable_count = 5;
        stats.inactive_count = 100;
        stats.external_page_count = 40;
        assert_eq!(clean_pages(&stats), 55);
        stats.external_page_count = 400;
        assert_eq!(clean_pages(&stats), 115);
    }

    /// `free_count` carries the speculative pages: never fewer than them.
    #[cfg(target_os = "macos")]
    #[test]
    fn free_count_includes_speculative_pages() {
        let (stats, _) = vm_statistics().expect("host statistics");
        assert!(stats.free_count >= stats.speculative_count);
    }

    /// Sampling never piles user references onto the host port: 100,000
    /// samples leave the right's reference count where it was.
    #[cfg(target_os = "macos")]
    #[test]
    fn sampling_holds_one_host_port_reference() {
        unsafe extern "C" {
            fn mach_port_get_refs(
                task: libc::mach_port_t,
                name: libc::mach_port_t,
                right: u32,
                refs: *mut u32,
            ) -> libc::kern_return_t;
            fn mach_port_deallocate(
                task: libc::mach_port_t,
                name: libc::mach_port_t,
            ) -> libc::kern_return_t;
        }
        const MACH_PORT_RIGHT_SEND: u32 = 0;
        let refs = || {
            let mut refs = 0;
            // SAFETY: queries this task's own send right into the out-int.
            #[allow(deprecated)]
            let rc = unsafe {
                mach_port_get_refs(
                    libc::mach_task_self(),
                    host_port(),
                    MACH_PORT_RIGHT_SEND,
                    &raw mut refs,
                )
            };
            assert_eq!(rc, libc::KERN_SUCCESS);
            refs
        };
        let _ = vm_statistics();
        let before = refs();
        // The probe sees a leak: each raw `mach_host_self` adds one.
        // SAFETY: takes, then returns, one reference to the host port.
        #[allow(deprecated)]
        unsafe {
            let raw = libc::mach_host_self();
            assert_eq!(raw, host_port());
            assert_eq!(refs(), before + 1);
            mach_port_deallocate(libc::mach_task_self(), raw);
        }
        assert_eq!(refs(), before);
        for _ in 0..100_000 {
            let _ = vm_statistics();
        }
        assert_eq!(refs(), before);
    }
}
