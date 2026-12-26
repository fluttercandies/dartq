//! Process-tree accounting for the analyzer faces: the summed RSS of a
//! process and every descendant, and the SIGKILL of such a tree.
//!
//! The official analyzer's memory lives in one process tree: the analysis
//! server, and on SDKs whose server spawns helpers, its descendants.
//! Analyzer plugins of the `analysis_server_plugin` system are isolates
//! inside the server process, so the server's own RSS already carries
//! them. Both functions read one process-table snapshot per call (the
//! kernel's list on macOS, `ps` elsewhere); callers sample only while an
//! analysis runs, so an idle resident server costs no sampling at all.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::process::Command;

/// One process in a [`table`]: its pid, its parent's, and its RSS in
/// KiB when the snapshot measured it (`None`: read when asked, in
/// [`rss_of`]).
pub(crate) type Row = (u32, u32, Option<u64>);

/// Every process with its parent, from one snapshot: on macOS the
/// kernel's process list, whose RSS [`rss_of`] reads for the processes it
/// sums; elsewhere (or when the list cannot be read) one `ps` snapshot
/// with every RSS. Empty when neither answers.
pub(crate) fn table() -> Vec<Row> {
    #[cfg(target_os = "macos")]
    if let Some(rows) = listed() {
        return rows;
    }
    ps_table()
}

/// The kernel's process list with each process's parent; `None` when the
/// list itself cannot be read, and the caller reads `ps` instead. A
/// process that has exited by its turn is not listed, nor is a zombie,
/// whose info the kernel no longer answers (`ESRCH`, as for an exited
/// one): it has exited, its children went to `launchd` and its RSS is
/// `ps`'s `0`. A process whose info the kernel refuses for another
/// reason (`EPERM`) is asked whether it lives and may be signaled
/// (`kill(pid, 0)`): one that has exited since is not listed, nor is one
/// this process may not signal — another user's, which it can neither
/// measure nor kill — but one it may signal can be its descendant (a
/// set-user-ID child keeps this user as its real user), so the list is
/// `None` and the parents are read from `ps`.
#[cfg(target_os = "macos")]
fn listed() -> Option<Vec<Row>> {
    let pids = all_pids()?;
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdshortinfo>()).ok()?;
    let mut rows = Vec::with_capacity(pids.len());
    for pid in pids {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
        // SAFETY: the out-buffer is a zeroed proc_bsdshortinfo of `size`
        // bytes.
        let filled = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDT_SHORTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if filled == size {
            // SAFETY: a full-size answer filled the (zeroed) struct.
            let info = unsafe { info.assume_init() };
            rows.push((u32::try_from(pid).ok()?, info.pbsi_ppid, None));
        } else if std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
            && u32::try_from(pid).is_ok_and(alive)
        {
            return None;
        }
    }
    Some(rows)
}

/// Every pid the kernel lists.
#[cfg(target_os = "macos")]
fn all_pids() -> Option<Vec<libc::pid_t>> {
    // SAFETY: a null buffer asks only for the count.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    grown(usize::try_from(count).ok()?, |pids| {
        let bytes = libc::c_int::try_from(std::mem::size_of_val(pids)).ok()?;
        // SAFETY: the buffer holds `bytes` bytes of pids.
        let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        usize::try_from(listed).ok().filter(|&listed| listed > 0)
    })
}

/// What `list` fills into a buffer of `count` pids and some room to
/// spare, the buffer doubled until the list leaves room: a list that
/// fills its buffer may have been cut short (processes started since the
/// count). `None` when `list` fails.
#[cfg(any(target_os = "macos", test))]
fn grown(
    count: usize,
    mut list: impl FnMut(&mut [libc::pid_t]) -> Option<usize>,
) -> Option<Vec<libc::pid_t>> {
    let mut capacity = count.checked_add(64)?;
    loop {
        let mut pids = vec![0; capacity];
        let listed = list(&mut pids)?;
        if listed < capacity {
            pids.truncate(listed);
            return Some(pids);
        }
        capacity = capacity.checked_mul(2)?;
    }
}

/// `pid`'s RSS in KiB as `ps` reads it; `None` when this process may not
/// read it (another user's) or it has exited.
#[cfg(target_os = "macos")]
fn rss_kib(pid: u32) -> Option<u64> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_taskinfo>()).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    // SAFETY: the out-buffer is a zeroed proc_taskinfo of `size` bytes.
    let filled = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: a full-size answer filled the (zeroed) struct.
    (filled == size).then(|| unsafe { info.assume_init() }.pti_resident_size / 1024)
}

/// Every process with its parent and RSS, from one `ps` snapshot.
fn ps_table() -> Vec<Row> {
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
                Some(fields.next()?.parse().ok()?),
            ))
        })
        .collect()
}

/// `root` followed by every descendant in `rows`, breadth first.
fn tree(rows: &[Row], root: u32) -> Vec<u32> {
    tree_excluding(rows, root, &[])
}

/// [`tree`], not descending into any pid of `stop` other than `root`: the
/// subtree of another accounted root is that root's to count.
pub(crate) fn tree_excluding(rows: &[Row], root: u32, stop: &[u32]) -> Vec<u32> {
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

/// The summed RSS in bytes of `members` in `rows`: each member's as the
/// snapshot measured it or, unmeasured, as the kernel reads it now — and
/// when it cannot read one (another user's process), every member's from
/// one `ps` snapshot.
pub(crate) fn rss_of(rows: &[Row], members: &[u32]) -> u64 {
    let mut total = 0u64;
    for pid in members {
        let Some(&(_, _, rss)) = rows.iter().find(|row| row.0 == *pid) else {
            continue;
        };
        #[cfg(target_os = "macos")]
        let rss = rss.or_else(|| rss_kib(*pid));
        let Some(rss) = rss else {
            return rss_of(&ps_table(), members);
        };
        total = total.saturating_add(rss.saturating_mul(1024));
    }
    total
}

/// The summed RSS in bytes of `root` and every descendant. `0` when the
/// process table cannot be read: a budget never trips on a blind host
/// (fail-open, the run queue's posture).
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

    /// A list that fills its buffer is read again into a larger one until
    /// it leaves room: none is cut short however many processes started
    /// since the count.
    #[test]
    fn a_full_list_grows_until_it_fits() {
        let running = 1000;
        let mut calls = 0;
        let pids = grown(10, |buffer| {
            calls += 1;
            let listed = buffer.len().min(running);
            for (slot, pid) in buffer.iter_mut().zip(1..) {
                *slot = pid;
            }
            Some(listed)
        })
        .expect("listed");
        assert_eq!(pids.len(), running);
        assert_eq!(pids.last(), Some(&1000));
        assert_eq!(calls, 5, "74, 148, 296, 592, 1184");
        assert_eq!(grown(10, |_| None), None);
    }

    /// The kernel's list holds every live child, with its parent, while
    /// hundreds of them run; a reaped one is gone.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_kernel_list_holds_every_child() {
        let mut children: Vec<std::process::Child> = (0..200)
            .map(|_| Command::new("sleep").arg("30").spawn().expect("spawn"))
            .collect();
        let rows = listed().expect("the kernel list");
        let me = std::process::id();
        for child in &children {
            assert!(
                rows.iter().any(|row| row.0 == child.id() && row.1 == me),
                "child {} listed under this process",
                child.id()
            );
        }
        let mut reaped = children.pop().expect("a child");
        reaped.kill().expect("kill");
        reaped.wait().expect("reap");
        let rows = listed().expect("the kernel list");
        assert!(!rows.iter().any(|row| row.0 == reaped.id()));
        for mut child in children {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// The tree walk collects grandchildren and ignores other branches.
    #[test]
    fn tree_collects_every_descendant_only() {
        let rows = [
            (10, 1, Some(5)),
            (11, 10, Some(5)),
            (12, 11, Some(5)),
            (20, 1, Some(5)),
            (13, 10, Some(5)),
        ];
        let mut members = tree(&rows, 10);
        members.sort_unstable();
        assert_eq!(members, [10, 11, 12, 13]);
    }

    /// The table's tree and RSS are `ps`'s: a shell and the child it
    /// waits for are its tree, and the tree's RSS is within what the two
    /// could move between two snapshots.
    #[test]
    fn the_table_reads_the_tree_and_rss_ps_reads() {
        // The shell names its sleep once it forked it: the tree is whole
        // from then on.
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30 & echo $!; wait"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("sh");
        let root = child.id();
        let mut forked = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.take().expect("stdout")),
            &mut forked,
        )
        .expect("the sleep's pid");
        let sleep: u32 = forked.trim().parse().expect("a pid");
        let members = tree(&table(), root);
        assert_eq!(members.len(), 2, "the shell and its sleep");
        assert!(members.contains(&sleep), "{members:?}");
        assert_eq!(members, tree(&ps_table(), root), "the tree ps reads");
        let (native, ps) = (rss_of(&table(), &members), rss_of(&ps_table(), &members));
        assert!(
            native > 0 && native.abs_diff(ps) < 16 << 20,
            "{native} vs {ps}"
        );
        // A process this one may not read (launchd's) is summed from ps.
        assert_eq!(rss_of(&table(), &[1]) > 0, rss_of(&ps_table(), &[1]) > 0);
        let _ = child.kill();
        let _ = child.wait();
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
        // Waits for the exit without reaping it: the zombie stays.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid out-pointer; WNOWAIT leaves the child
        // waitable, so `child.wait()` below still reaps it.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0, "{}", std::io::Error::last_os_error());
        assert!(!is(pid, start), "an exited child is not its process");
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
