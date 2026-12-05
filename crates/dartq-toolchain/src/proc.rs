//! Process-tree accounting for the analyzer faces: the summed RSS of a
//! process and every descendant, and the SIGKILL of such a tree.
//!
//! The official analyzer's memory lives in one process tree: the analysis
//! server, and on SDKs whose server spawns helpers, its descendants.
//! Analyzer plugins of the `analysis_server_plugin` system are isolates
//! inside the server process, so the server's own RSS already carries
//! them. Both functions read one `ps` snapshot per call; callers sample
//! only while an analysis runs, so an idle resident server costs no
//! sampling at all.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::process::Command;

/// `(pid, ppid, rss KiB)` for every process, from one `ps` snapshot.
/// Empty when `ps` cannot answer.
pub(crate) fn table() -> Vec<(u32, u32, u64)> {
    let Ok(output) = Command::new("ps")
        .args(["-axo", "pid=,ppid=,rss="])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((
                fields.next()?.parse().ok()?,
                fields.next()?.parse().ok()?,
                fields.next()?.parse().ok()?,
            ))
        })
        .collect()
}

/// `root` followed by every descendant in `rows`, breadth first.
fn tree(rows: &[(u32, u32, u64)], root: u32) -> Vec<u32> {
    tree_excluding(rows, root, &[])
}

/// [`tree`], not descending into any pid of `stop` other than `root`: the
/// subtree of another accounted root is that root's to count.
pub(crate) fn tree_excluding(rows: &[(u32, u32, u64)], root: u32, stop: &[u32]) -> Vec<u32> {
    let mut members = vec![root];
    let mut next = 0;
    while let Some(&pid) = members.get(next) {
        next += 1;
        members.extend(
            rows.iter()
                .filter(|&&(child, ppid, _)| ppid == pid && child != pid && !stop.contains(&child))
                .map(|&(child, _, _)| child),
        );
    }
    members
}

/// The summed RSS in bytes of `members` in `rows`.
pub(crate) fn rss_of(rows: &[(u32, u32, u64)], members: &[u32]) -> u64 {
    members
        .iter()
        .filter_map(|pid| rows.iter().find(|row| row.0 == *pid))
        .map(|&(_, _, rss)| rss.saturating_mul(1024))
        .sum()
}

/// The summed RSS in bytes of `root` and every descendant. `0` when `ps`
/// cannot answer: a budget never trips on a blind host (fail-open, the
/// run queue's posture).
#[must_use]
pub fn tree_rss_bytes(root: u32) -> u64 {
    let rows = table();
    rss_of(&rows, &tree(&rows, root))
}

/// SIGKILLs every descendant of `root`, then `root`. Best effort: a pid
/// that already exited is skipped by the kernel; when `ps` cannot answer
/// only `root` is signaled.
pub fn kill_tree(root: u32) {
    let rows = table();
    let members = if rows.is_empty() {
        vec![root]
    } else {
        tree(&rows, root)
    };
    for &pid in members.iter().rev() {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            continue;
        };
        if pid > 1 {
            // SAFETY: signal delivery to a pid of a tree this process
            // spawned; a recycled pid is the accepted best-effort risk of
            // every pid-based reaper.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// When `pid` started, as an opaque instant that only compares equal for
/// the same process: microseconds since the epoch on macOS, clock ticks
/// since boot on Linux. `None` when no such process exists — the pid-reuse
/// guard of every reaper that kills by a recorded pid.
#[must_use]
pub fn started(pid: u32) -> Option<u64> {
    status(pid).map(|(start, _)| start)
}

/// `pid`'s start ([`started`]) and whether it is a zombie: exited, its
/// entry kept until its parent waits for it.
fn status(pid: u32) -> Option<(u64, bool)> {
    let pid = libc::c_int::try_from(pid).ok().filter(|&pid| pid > 0)?;
    // A zombie has no BSD info: proc_pidinfo refuses it, so macOS answers
    // `None` for it and only Linux reads the state.
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
        // SAFETY: the out-buffer is a zeroed proc_bsdinfo of `size` bytes.
        let filled = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        // SAFETY: a full-size answer filled the (zeroed) struct.
        let info = (filled == size).then(|| unsafe { info.assume_init() })?;
        let start = info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec);
        Some((start, false))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat_status(&stat)
    }
}

/// A `/proc/<pid>/stat` line's start (field 22, `starttime`) and zombie
/// state (field 3: `Z`, or `X` while being torn down). The fields after
/// the parenthesized command start at field 3.
#[cfg(any(not(target_os = "macos"), test))]
fn stat_status(stat: &str) -> Option<(u64, bool)> {
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    let starttime = fields.nth(18)?.parse().ok()?;
    Some((starttime, matches!(state, "Z" | "X")))
}

/// Whether `pid` is the live process that started at `start`
/// ([`started`]): a zombie has exited, whatever its entry says.
#[must_use]
pub fn is(pid: u32, start: u64) -> bool {
    status(pid) == Some((start, false))
}

/// The process group `pid` belongs to; `None` when it does not exist.
#[must_use]
pub fn group_of(pid: u32) -> Option<u32> {
    let pid = libc::pid_t::try_from(pid).ok().filter(|&pid| pid > 0)?;
    // SAFETY: getpgid only reads the process table.
    let group = unsafe { libc::getpgid(pid) };
    u32::try_from(group).ok()
}

/// Every descendant of `root` (not `root` itself), from one `ps` snapshot.
#[must_use]
pub fn descendants(root: u32) -> Vec<u32> {
    let mut members = tree(&table(), root);
    members.remove(0);
    members
}

/// The `n` heaviest programs outside `skip`, by summed RSS bytes across
/// their processes (twenty browser helpers are one program): name,
/// process count, bytes, heaviest first. Empty when `ps` cannot answer.
#[must_use]
pub fn heaviest(n: usize, skip: &[u32]) -> Vec<(String, usize, u64)> {
    let Ok(output) = Command::new("ps")
        .args(["-axo", "pid=,rss=,comm="])
        .output()
    else {
        return Vec::new();
    };
    let mut programs: Vec<(String, usize, u64)> = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        let (Some(pid), Some(rss)) = (
            fields.next().and_then(|pid| pid.parse::<u32>().ok()),
            fields.next().and_then(|rss| rss.parse::<u64>().ok()),
        ) else {
            continue;
        };
        let command = fields.collect::<Vec<_>>().join(" ");
        let name = command.rsplit('/').next().unwrap_or_default();
        if skip.contains(&pid) || name.is_empty() {
            continue;
        }
        let bytes = rss.saturating_mul(1024);
        match programs.iter_mut().find(|(known, _, _)| known == name) {
            Some(program) => {
                program.1 += 1;
                program.2 += bytes;
            }
            None => programs.push((name.to_owned(), 1, bytes)),
        }
    }
    programs.sort_by_key(|program| std::cmp::Reverse(program.2));
    programs.truncate(n);
    programs
}

/// The machine's physical memory in bytes; `0` when the host does not say.
#[must_use]
pub fn physical_memory() -> u64 {
    // SAFETY: sysconf only reads configuration values.
    let (pages, page) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    match (u64::try_from(pages), u64::try_from(page)) {
        (Ok(pages), Ok(page)) => pages.saturating_mul(page),
        _ => 0,
    }
}

/// The peak RSS in bytes of the heaviest child process this process has
/// waited for (descendants its children waited for included):
/// `getrusage(RUSAGE_CHILDREN)`. A peak of one process, not of a tree, at
/// no sampling cost; `0` when the host does not say.
#[must_use]
pub fn children_peak_rss() -> u64 {
    rusage_peak(libc::RUSAGE_CHILDREN)
}

fn rusage_peak(who: libc::c_int) -> u64 {
    // SAFETY: getrusage fills the zeroed struct it is handed.
    let usage = unsafe {
        let mut usage = std::mem::zeroed::<libc::rusage>();
        if libc::getrusage(who, &raw mut usage) != 0 {
            return 0;
        }
        usage
    };
    let max = u64::try_from(usage.ru_maxrss).unwrap_or(0);
    // Bytes on macOS, KiB elsewhere.
    if cfg!(target_os = "macos") {
        max
    } else {
        max.saturating_mul(1024)
    }
}

/// The peak RSS in bytes of this process itself:
/// `getrusage(RUSAGE_SELF)`; `0` when the host does not say.
#[must_use]
pub fn self_peak_rss() -> u64 {
    rusage_peak(libc::RUSAGE_SELF)
}

/// Whether `pid` names a live process (`kill(pid, 0)`); pid 0 and pids
/// past `pid_t` are never alive.
#[must_use]
pub fn alive(pid: u32) -> bool {
    match libc::pid_t::try_from(pid) {
        // SAFETY: signal 0 performs the existence check only.
        Ok(pid) if pid > 0 => unsafe { libc::kill(pid, 0) == 0 },
        _ => false,
    }
}

/// Whether `pid` is alive AND its command line contains every `needle` —
/// the pid-reuse guard for every pid-file reaper: a recycled pid that now
/// names an unrelated process fails the match and is never signaled.
/// The check reads the process's own arguments, not a recorded hint, so
/// it cannot be fooled by a stale file. `ps` is the one table the
/// process table already walks; an unreadable command line is not a
/// match.
#[must_use]
pub fn alive_and_cmdline(pid: u32, needles: &[&str]) -> bool {
    if needles.is_empty() {
        return alive(pid);
    }
    let Ok(output) = Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let cmdline = String::from_utf8_lossy(&output.stdout);
    needles.iter().all(|needle| cmdline.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tree walk collects grandchildren and ignores other branches.
    #[test]
    fn tree_collects_every_descendant_only() {
        let rows = [
            (10, 1, 5),
            (11, 10, 5),
            (12, 11, 5),
            (20, 1, 5),
            (13, 10, 5),
        ];
        let mut members = tree(&rows, 10);
        members.sort_unstable();
        assert_eq!(members, [10, 11, 12, 13]);
    }

    #[test]
    fn a_stat_line_reads_its_start_and_zombie_state() {
        let line = |state: &str| {
            format!(
                "42 (a (tricky) name) {state} 1 42 42 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 98765 0 0"
            )
        };
        assert_eq!(stat_status(&line("S")), Some((98765, false)));
        assert_eq!(stat_status(&line("Z")), Some((98765, true)));
        assert_eq!(stat_status("garbage"), None);
    }

    /// A child that exited but was not waited for is a zombie: it is not
    /// the live process [`is`] asks about.
    #[test]
    fn a_zombie_is_not_its_process() {
        let mut child = Command::new("true").spawn().expect("true");
        let pid = child.id();
        let start = started(pid).expect("start");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while is(pid, start) {
            assert!(
                std::time::Instant::now() < deadline,
                "the child never exited"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let ps = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("ps");
        assert!(
            String::from_utf8_lossy(&ps.stdout).starts_with('Z'),
            "not yet waited for, the child is a zombie"
        );
        let _ = child.wait();
    }

    /// The pid-reuse guard: this test's own process is alive and its
    /// command line contains "dartq" (the test binary), but a nonsense
    /// needle or a dead pid never matches — a recycled pid naming an
    /// unrelated process is never the match a reaper kills.
    #[test]
    #[cfg(unix)]
    fn alive_and_cmdline_matches_needles_and_refuses_the_rest() {
        let me = std::process::id();
        assert!(alive_and_cmdline(me, &[]));
        // The cargo test binary's path always names the workspace.
        assert!(alive_and_cmdline(me, &["dartq"]));
        assert!(!alive_and_cmdline(me, &["definitely-not-in-this-cmdline"]));
        assert!(
            !alive_and_cmdline(me, &["dartq", "and-a-second-needle-that-is-absent"]),
            "every needle must match"
        );
        assert!(!alive_and_cmdline(999_999_999, &["dartq"]));
    }

    /// A live process whose cmdline matches one needle but not a foreign
    /// `--cache` path is never matched — a sibling worktree's server
    /// survives this daemon's stale `server.pid` reap. A live `sleep 30`
    /// child's cmdline is exactly `sleep 30`: a foreign `--cache` needle
    /// is absent, both real needles present.
    #[test]
    #[cfg(unix)]
    fn alive_and_cmdline_needs_every_needle() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep");
        let pid = child.id();
        // Present needle matches; the foreign cache needle never does.
        assert!(alive_and_cmdline(pid, &["sleep"]));
        assert!(!alive_and_cmdline(
            pid,
            &["sleep", "--cache=/totally/other/daemon/cache"]
        ));
        // Both needles of THIS daemon's reap match.
        assert!(alive_and_cmdline(pid, &["sleep", "30"]));
        let _ = child.kill();
        let _ = child.wait();
    }
}
