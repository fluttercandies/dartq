//! Host memory as admission sees it: the bytes the OS can hand a new job
//! without compressing or swapping anybody's working set, and the OS's own
//! pressure level.
//!
//! * **Available.** macOS: free (speculative included) + purgeable + the
//!   inactive pages that are file-backed (`min(inactive, external)`), from
//!   `host_statistics64`. Anonymous pages — active or inactive — are left
//!   out: reclaiming them goes through the compressor and swap, the work
//!   that freezes the desktop, so memory the compressor holds never counts
//!   as free. (`kern.memorystatus_level`, the earlier figure, counts active
//!   pages too: on a 24 GB Mac with 11 GB in the compressor it read 36 %
//!   while only 3–4 GB were clean.) Linux: `MemAvailable`, the kernel's
//!   own estimate of the same thing.
//! * **Level.** macOS: `kern.memorystatus_vm_pressure_level` (2 warn,
//!   4 critical), raised to warn while the host swaps out faster than
//!   [`SWAP_STORM`]. Linux: PSI (`/proc/pressure/memory`): `some avg10 ≥
//!   10` warn, `full avg10 ≥ 5` critical — every runnable task stalled on
//!   memory for 5 % of the last ten seconds is already a stuttering
//!   desktop.
//!
//! Both figures take an environment override ([`AVAILABLE_ENV`],
//! [`PRESSURE_ENV`]): the injected signal source for tests.

use std::sync::Mutex;
use std::time::Instant;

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

/// The available figure: [`AVAILABLE_ENV`] when set, else the OS's.
/// `None` when unreadable.
#[must_use]
pub fn available() -> Option<u64> {
    if let Some(bytes) = std::env::var(AVAILABLE_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|&bytes| bytes > 0)
    {
        return Some(bytes);
    }
    available_os()
}

/// The pressure level: [`PRESSURE_ENV`] when set, else the OS's
/// ([`Level::Normal`] where the OS has no signal).
#[must_use]
pub fn level() -> Level {
    if let Some(level) = std::env::var(PRESSURE_ENV)
        .ok()
        .and_then(|value| Level::parse(&value))
    {
        return level;
    }
    level_os()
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

/// The swap-out rate over the last second or more, from successive calls
/// of this process: `(when, swapped-out bytes)` of the window's start.
static SWAPOUTS: Mutex<Option<(Instant, u64)>> = Mutex::new(None);

/// The swap-out rate of this process's sampling window ([`SWAPOUTS`]).
fn swap_rate(now: Instant, swapped: u64) -> Option<u64> {
    rate(&mut *SWAPOUTS.lock().ok()?, now, swapped)
}

/// The rate in bytes per second since `window`'s start, which moves once
/// it is a second old; `None` on the first sample and inside the second.
fn rate(window: &mut Option<(Instant, u64)>, now: Instant, swapped: u64) -> Option<u64> {
    let Some((since, base)) = *window else {
        *window = Some((now, swapped));
        return None;
    };
    let elapsed = now.duration_since(since).as_millis();
    if elapsed < 1000 {
        return None;
    }
    *window = Some((now, swapped));
    u64::try_from(u128::from(swapped.saturating_sub(base)) * 1000 / elapsed).ok()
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

/// `host_statistics64(HOST_VM_INFO64)` and the page size its counts are in.
#[cfg(target_os = "macos")]
fn vm_statistics() -> Option<(libc::vm_statistics64, u64)> {
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: the out-buffer is a zeroed vm_statistics64 and `count` its
    // size in natural_t words; the host port is this task's send right.
    #[allow(deprecated)]
    let rc = unsafe {
        libc::host_statistics64(
            libc::mach_host_self(),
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

/// Free (speculative included) + purgeable + file-backed inactive pages.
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
fn level_os() -> Level {
    let kernel = match kernel_level() {
        Some(4..) => Level::Critical,
        Some(2..) => Level::Warn,
        _ => Level::Normal,
    };
    let storm = vm_statistics()
        .and_then(|(stats, page)| swap_rate(Instant::now(), stats.swapouts.saturating_mul(page)))
        .is_some_and(|rate| rate >= SWAP_STORM);
    if storm {
        kernel.max(Level::Warn)
    } else {
        kernel
    }
}

#[cfg(target_os = "linux")]
fn available_os() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kib.saturating_mul(1024))
}

#[cfg(target_os = "linux")]
fn level_os() -> Level {
    let psi =
        std::fs::read_to_string("/proc/pressure/memory").map_or(Level::Normal, |text| psi(&text));
    let swapped = std::fs::read_to_string("/proc/vmstat")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("pswpout "))
                .and_then(|pages| pages.trim().parse::<u64>().ok())
        });
    // SAFETY: sysconf only reads a configuration value.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    let storm = swapped
        .and_then(|pages| swap_rate(Instant::now(), pages.saturating_mul(page)))
        .is_some_and(|rate| rate >= SWAP_STORM);
    if storm { psi.max(Level::Warn) } else { psi }
}

/// The level a `/proc/pressure/memory` text reads.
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
    if avg10("full") >= 5.0 {
        Level::Critical
    } else if avg10("some") >= 10.0 {
        Level::Warn
    } else {
        Level::Normal
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn available_os() -> Option<u64> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn level_os() -> Level {
    Level::Normal
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn psi_reads_some_as_warn_and_full_as_critical() {
        let calm = "some avg10=0.12 avg60=0.10 avg300=0.05 total=1\n\
                    full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        let warn = "some avg10=12.50 avg60=3.00 avg300=1.00 total=1\n\
                    full avg10=1.00 avg60=0.00 avg300=0.00 total=0\n";
        let critical = "some avg10=40.00 avg60=3.00 avg300=1.00 total=1\n\
                        full avg10=7.25 avg60=0.00 avg300=0.00 total=0\n";
        assert_eq!(psi(calm), Level::Normal);
        assert_eq!(psi(warn), Level::Warn);
        assert_eq!(psi(critical), Level::Critical);
        assert_eq!(psi(""), Level::Normal);
    }

    #[test]
    fn the_swap_rate_needs_a_second_of_window() {
        let start = Instant::now();
        let mut window = None;
        assert_eq!(
            rate(&mut window, start, 0),
            None,
            "the first sample opens it"
        );
        assert_eq!(
            rate(&mut window, start + Duration::from_millis(500), 1 << 30),
            None
        );
        assert_eq!(
            rate(&mut window, start + Duration::from_secs(2), 64 << 20),
            Some(32 << 20)
        );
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
}
