//! Orphan defense: a dartq process that dies — `kill -9` included — takes
//! the processes it started down with it.
//!
//! * **The record.** A process that starts children it must not outlive
//!   ([`watch`]) or that leads a process group it owns ([`lead`]) keeps a
//!   record under `<ledger>/procs/`: its pid and start time, its role and
//!   label, its guard, and each watched child's pid and start time. The
//!   start time is the pid-reuse guard: a recorded pid that now names a
//!   different process is never signaled.
//! * **The guard.** The first record starts a guard: this same binary,
//!   `__guard`, in a process group of its own, whose stdin is a pipe only
//!   the owner holds (the write end is close-on-exec, so no child inherits
//!   it). The owner's death closes the pipe whatever killed it, and the
//!   guard also watches the owner itself — kqueue `EVFILT_PROC`/`NOTE_EXIT`
//!   on macOS, `PR_SET_PDEATHSIG` plus the parent pid on Linux. Either way
//!   it reads the record and reaps ([`reap`]): every watched child still
//!   alive with its process tree — SIGTERM, a one-second grace, then
//!   SIGKILL. A child that exits on stdin EOF by itself (the plugin host)
//!   is the first line; the guard is the line that holds for the ones that
//!   do not (the analysis server ignores EOF). A guard that dies before
//!   its owner is started again ([`supervise`]).
//! * **Groups.** A process group is signaled whole only when dartq made it
//!   ([`own_group`]: a watched child that leads its group, or an owner
//!   whose dartq parent started it as a group leader) and every member is
//!   a verified target; otherwise only the verified members go. A
//!   shell's job group (`dartq … | tee`) is never dartq's: its other
//!   members are not dartq's descendants and are never signaled.
//! * **The sweep.** A record whose owner and guard are both dead (a
//!   `kill -9` of the whole group, a crash of the guard) is reaped by the
//!   next dartq command to start ([`sweep`]).
//!
//! Only the dartq binary arms this ([`enable`]): a library caller (a test
//! harness) has no `__guard` entry to start.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child as Process, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::proc;

/// The guard's argv marker.
pub const GUARD_ARG: &str = "__guard";
/// The record the guard reaps.
const RECORD_ENV: &str = "DARTQ_GUARD_RECORD";
/// The pid the guard watches.
const OWNER_ENV: &str = "DARTQ_GUARD_OWNER";
/// Marks a dartq process its dartq parent started as a process-group
/// leader ([`own_group`]).
const GROUP_ENV: &str = "DARTQ_GUARD_GROUP";
/// How long a reaped process has between SIGTERM and SIGKILL.
const GRACE: Duration = Duration::from_secs(1);
/// How long a dead guard's owner waits before starting the next: a host
/// that keeps killing guards costs one spawn a second, and an owner dying
/// with its guard (`kill -9` of both) does not race a fresh guard.
const RESPAWN_DELAY: Duration = Duration::from_secs(1);

/// One recorded process.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Proc {
    pub pid: u32,
    pub start: u64,
    pub role: String,
}

impl Proc {
    /// Whether the recorded process still runs (the same start time).
    #[must_use]
    pub fn alive(&self) -> bool {
        proc::is(self.pid, self.start)
    }
}

/// One owner's record.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Record {
    pub owner: Proc,
    /// What the owner serves (a worktree, a project directory).
    pub label: String,
    /// Whether the owner leads a process group dartq made for it
    /// ([`own_group`]).
    pub group: bool,
    pub guard: Option<Proc>,
    pub children: Vec<Proc>,
}

impl Record {
    /// Whether nobody is left to reap this record's children: the owner
    /// and its guard are both gone.
    #[must_use]
    pub fn orphaned(&self) -> bool {
        !self.owner.alive() && !self.guard.as_ref().is_some_and(Proc::alive)
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<State>> = Mutex::new(None);

struct State {
    path: PathBuf,
    record: Record,
    /// The pipe whose write end keeps the guard waiting; held for the
    /// process's life (the guard itself is [`supervise`]'s).
    pipe: Option<ChildStdin>,
    /// Whether the one spawn attempt ran (a failed one is not retried on
    /// every watch).
    spawned: bool,
}

/// Arms the guard for this process: only the dartq binary calls it, its
/// own executable being the guard's.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// The guard's entry: `Some(exit code)` when this process was started as
/// one (`argv[1]` is [`GUARD_ARG`] and the owner is named), `None` for
/// every other invocation.
#[must_use]
pub fn serve(argv1: Option<&std::ffi::OsStr>) -> Option<u8> {
    if argv1 != Some(std::ffi::OsStr::new(GUARD_ARG)) {
        return None;
    }
    let owner: u32 = std::env::var(OWNER_ENV).ok()?.parse().ok()?;
    let path = PathBuf::from(std::env::var_os(RECORD_ENV)?);
    // The guard outlives terminal hangups and Ctrl-C: those are the
    // owner's to take, and its death is the guard's cue.
    // SAFETY: setting signal dispositions to SIG_IGN.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    wait_for_exit(owner);
    if let Some(record) = read(&path) {
        reap(&record);
    }
    let _ = fs::remove_file(&path);
    Some(0)
}

/// Starts `command` as the leader of a process group of its own and tells
/// it so: a dartq resident started this way may claim the group
/// ([`lead`]).
pub fn own_group(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    command.process_group(0).env(GROUP_ENV, "1");
}

/// Declares this process's role and label, and the process group it
/// leads when its dartq parent made it ([`own_group`]): a group this
/// process merely leads (a daemon started by hand as a shell's job, its
/// pipeline partners in the group) is never claimed.
pub fn lead(role: &str, label: &str) {
    // SAFETY: getpgrp only reads this process's group.
    let leads = i64::from(unsafe { libc::getpgrp() }) == i64::from(std::process::id());
    let leads = leads && std::env::var_os(GROUP_ENV).is_some_and(|value| value == "1");
    update(|record| {
        role.clone_into(&mut record.owner.role);
        label.clone_into(&mut record.label);
        record.group = leads;
    });
}

/// Watches the child `pid` (in `role`): when this process dies, the child
/// goes with its process tree, and with its group when it leads one.
/// Fire and forget: a child that already exited is pruned at the next
/// update, and its pid is never signaled once reused.
pub fn watch(pid: u32, role: &str) {
    let Some(start) = proc::started(pid) else {
        return;
    };
    update(|record| {
        record.children.retain(Proc::alive);
        record.children.push(Proc {
            pid,
            start,
            role: role.to_owned(),
        });
    });
}

fn update(change: impl FnOnce(&mut Record)) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let Ok(mut state) = STATE.lock() else {
        return;
    };
    if state.is_none() {
        *state = open();
    }
    let Some(state) = state.as_mut() else {
        return;
    };
    change(&mut state.record);
    if !state.spawned {
        state.spawned = true;
        if let Some((guard, pipe)) = spawn_guard(&state.path) {
            state.record.guard = guard_proc(&guard);
            state.pipe = Some(pipe);
            supervise(guard);
        }
    }
    let _ = write(&state.path, &state.record);
}

fn guard_proc(guard: &Process) -> Option<Proc> {
    Some(Proc {
        pid: guard.id(),
        start: proc::started(guard.id())?,
        role: "guard".into(),
    })
}

/// Waits on the guard from a thread of its own and starts the next one
/// when it dies before this process (a `kill -9` of the guard alone):
/// the record names the new guard, whose pipe replaces the old. A failed
/// spawn ends the watch — the next dartq command's sweep is the line
/// left.
fn supervise(guard: Process) {
    let watch = move || {
        let mut guard = guard;
        loop {
            let pid = guard.id();
            let start = proc::started(pid);
            // Only this thread waits on the guard; should anything else
            // reap it, its liveness says when it is gone.
            if guard.wait().is_err() {
                while start.is_some_and(|start| proc::is(pid, start)) {
                    std::thread::sleep(RESPAWN_DELAY);
                }
            }
            std::thread::sleep(RESPAWN_DELAY);
            let Ok(mut state) = STATE.lock() else {
                return;
            };
            let Some(state) = state.as_mut() else {
                return;
            };
            let Some((next, pipe)) = spawn_guard(&state.path) else {
                state.record.guard = None;
                state.pipe = None;
                let _ = write(&state.path, &state.record);
                return;
            };
            state.record.guard = guard_proc(&next);
            state.pipe = Some(pipe);
            let _ = write(&state.path, &state.record);
            guard = next;
        }
    };
    let _ = std::thread::Builder::new()
        .name("dartq-guard-watch".into())
        .spawn(watch);
}

/// This process's fresh state: its record path and an empty record.
fn open() -> Option<State> {
    let pid = std::process::id();
    let start = proc::started(pid)?;
    let dir = procs_dir()?;
    fs::create_dir_all(&dir).ok()?;
    let role = std::env::args().nth(1).unwrap_or_else(|| "dartq".into());
    let label = std::env::current_dir()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    Some(State {
        path: dir.join(format!("p-{pid}-{start}.json")),
        record: Record {
            owner: Proc { pid, start, role },
            label,
            group: false,
            guard: None,
            children: Vec::new(),
        },
        pipe: None,
        spawned: false,
    })
}

fn spawn_guard(record: &Path) -> Option<(Process, ChildStdin)> {
    use std::os::unix::process::CommandExt as _;
    let exe = std::env::current_exe().ok()?;
    let mut command = Command::new(exe);
    crate::ledger::detach(&mut command);
    let mut guard = command
        .arg(GUARD_ARG)
        .env(OWNER_ENV, std::process::id().to_string())
        .env(RECORD_ENV, record)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove(GROUP_ENV)
        .process_group(0)
        .spawn()
        .ok()?;
    let stdin = guard.stdin.take()?;
    Some((guard, stdin))
}

/// `<ledger>/procs`.
fn procs_dir() -> Option<PathBuf> {
    crate::ledger::ledger_dir().map(|dir| dir.join("procs"))
}

fn read(path: &Path) -> Option<Record> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write(path: &Path, record: &Record) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    fs::write(&temp, serde_json::to_vec(record).map_err(io::Error::other)?)?;
    fs::rename(&temp, path)
}

/// Every record on the machine, with its path.
#[must_use]
pub fn records() -> Vec<(PathBuf, Record)> {
    let Some(dir) = procs_dir() else {
        return Vec::new();
    };
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| Some((path.clone(), read(&path)?)))
        .collect()
}

/// The startup sweep: reaps and removes every orphaned record
/// ([`Record::orphaned`]). A record whose owner or guard lives is theirs.
pub fn sweep() {
    for (path, record) in records() {
        if record.orphaned() {
            reap(&record);
            let _ = fs::remove_file(path);
        }
    }
}

/// Takes down what `record` owns: each watched child still alive (the
/// same start time) with its process tree. SIGTERM, then SIGKILL to
/// whatever outlives [`GRACE`]; each pid is re-checked against the start
/// time it had when it was picked right before each signal, so a pid
/// recycled meanwhile is never hit. A group dartq made — a watched child
/// that leads its own, or the owner's when [`Record::group`] holds and its
/// pid was not reused — is signaled whole only while every member is a
/// picked target ([`plan`]). Build daemons meant to outlive any one build
/// ([`SPARED`]) are left alone, with their own trees.
pub fn reap(record: &Record) {
    let roots: Vec<u32> = record
        .children
        .iter()
        .filter(|child| child.alive())
        .map(|child| child.pid)
        .collect();
    if roots.is_empty() {
        return;
    }
    let mut groups: Vec<u32> = roots
        .iter()
        .copied()
        .filter(|&pid| proc::group_of(pid) == Some(pid))
        .collect();
    // A dead leader's group outlives it while any member lives, and its id
    // is not reused meanwhile; a live process at the owner's pid with
    // another start is a reuse, and its group is not ours.
    if record.group
        && proc::started(record.owner.pid).is_none_or(|start| start == record.owner.start)
    {
        groups.push(record.owner.pid);
    }
    let me = std::process::id();
    let first = Picked::of(&plan(&rows(), &roots, &groups, me));
    if first.pids.is_empty() {
        return;
    }
    first.signal(libc::SIGTERM);
    let deadline = Instant::now() + GRACE;
    while Instant::now() < deadline && first.pids.iter().any(|&(pid, start)| proc::is(pid, start)) {
        std::thread::sleep(Duration::from_millis(25));
    }
    let mut last = Picked::of(&plan(&rows(), &roots, &groups, me));
    // The first pick's processes stay targets though their parents died
    // (a reparented grandchild is no longer in any root's tree).
    for picked in first.pids {
        if !last.pids.iter().any(|&(pid, _)| pid == picked.0) {
            last.pids.push(picked);
        }
    }
    last.signal(libc::SIGKILL);
}

/// Command-line marks of the build daemons a reap spares: Gradle's and
/// Kotlin's compile daemons outlive the build that started them by design
/// (the next build reuses them), and they exit on their own idle timeout.
const SPARED: [&str; 2] = ["org.gradle.launcher.daemon", "KotlinCompileDaemon"];

/// One `ps` row: pid, ppid, pgid, command line.
type Row = (u32, u32, u32, String);

fn rows() -> Vec<Row> {
    let Ok(output) = Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,pgid=,command="])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let mut number = || fields.next()?.parse::<u32>().ok();
            let ids = (number()?, number()?, number()?);
            Some((ids.0, ids.1, ids.2, fields.collect::<Vec<_>>().join(" ")))
        })
        .collect()
}

/// What one reap pass signals.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    /// The trees of the roots, minus the [`SPARED`] daemons' trees and
    /// the reaping process.
    pids: Vec<u32>,
    /// The groups whose every member is in `pids`.
    whole: Vec<u32>,
}

/// The reap's targets over one snapshot: the trees of `roots` (watched
/// children, already checked against their recorded starts). A member of
/// one of `groups` that is not in those trees — a shell job's pipeline
/// partner, a process that joined the group from elsewhere — is never a
/// target, and its group is then never signaled whole.
fn plan(rows: &[Row], roots: &[u32], groups: &[u32], me: u32) -> Plan {
    let spared = |pid: u32| {
        rows.iter()
            .find(|row| row.0 == pid)
            .is_some_and(|row| SPARED.iter().any(|mark| row.3.contains(mark)))
    };
    let mut queue: Vec<u32> = roots.to_vec();
    let mut pids = Vec::new();
    while let Some(pid) = queue.pop() {
        if pids.contains(&pid) || spared(pid) || pid == me {
            continue;
        }
        pids.push(pid);
        queue.extend(rows.iter().filter(|row| row.1 == pid).map(|row| row.0));
    }
    let whole = groups
        .iter()
        .copied()
        .filter(|&group| {
            let mut members = rows.iter().filter(|row| row.2 == group).peekable();
            members.peek().is_some() && members.all(|row| pids.contains(&row.0))
        })
        .collect();
    Plan { pids, whole }
}

/// A [`Plan`] with each pid's start time, read when it was picked.
struct Picked {
    pids: Vec<(u32, u64)>,
    whole: Vec<u32>,
}

impl Picked {
    fn of(plan: &Plan) -> Self {
        Self {
            pids: plan
                .pids
                .iter()
                .filter_map(|&pid| Some((pid, proc::started(pid)?)))
                .collect(),
            whole: plan.whole.clone(),
        }
    }

    /// Signals every picked process that is still the one picked: a whole
    /// group at once while all its picked members still are (a member
    /// forked since is a picked process's child), and the rest one by one.
    fn signal(&self, signal: libc::c_int) {
        let current = |pid: u32| {
            self.pids
                .iter()
                .any(|&(picked, start)| picked == pid && proc::is(pid, start))
        };
        let mut done = Vec::new();
        for &group in &self.whole {
            let members: Vec<u32> = (self.pids.iter())
                .filter(|&&(pid, _)| proc::group_of(pid) == Some(group))
                .map(|&(pid, _)| pid)
                .collect();
            if let Ok(id) = libc::pid_t::try_from(group)
                && id > 1
                && !members.is_empty()
                && members.iter().all(|&pid| current(pid))
            {
                // SAFETY: a group of picked processes only, checked above.
                unsafe { libc::killpg(id, signal) };
                done.extend(members);
            }
        }
        for &(pid, start) in &self.pids {
            if done.contains(&pid) || !proc::is(pid, start) {
                continue;
            }
            if let Ok(pid) = libc::pid_t::try_from(pid)
                && pid > 1
            {
                // SAFETY: a picked process, its start time re-checked.
                unsafe { libc::kill(pid, signal) };
            }
        }
    }
}

/// Blocks until `owner` is gone: stdin (the owner's pipe) reads EOF, or
/// the kernel reports the owner's exit.
#[cfg(target_os = "macos")]
fn wait_for_exit(owner: u32) {
    // SAFETY: kqueue/kevent over a zeroed change list this frame owns; the
    // descriptors are this process's stdin and a fresh kqueue.
    unsafe {
        let queue = libc::kqueue();
        if queue < 0 {
            return drain_stdin();
        }
        let mut change: libc::kevent = std::mem::zeroed();
        change.ident = owner as usize;
        change.filter = libc::EVFILT_PROC;
        change.flags = libc::EV_ADD | libc::EV_ONESHOT;
        change.fflags = libc::NOTE_EXIT;
        if libc::kevent(
            queue,
            &raw const change,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        ) != 0
        {
            // ESRCH: the owner is already gone.
            return;
        }
        change = std::mem::zeroed();
        change.ident = 0;
        change.filter = libc::EVFILT_READ;
        change.flags = libc::EV_ADD;
        libc::kevent(
            queue,
            &raw const change,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        );
        let mut buf = [0u8; 256];
        loop {
            let mut event: libc::kevent = std::mem::zeroed();
            let got = libc::kevent(
                queue,
                std::ptr::null(),
                0,
                &raw mut event,
                1,
                std::ptr::null(),
            );
            if got < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if got <= 0 || event.filter == libc::EVFILT_PROC {
                return;
            }
            if libc::read(0, buf.as_mut_ptr().cast(), buf.len()) <= 0 {
                return;
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn wait_for_exit(owner: u32) {
    extern "C" fn wake(_: libc::c_int) {}
    // SAFETY: an empty handler for the parent-death signal (it only
    // interrupts the poll below) and prctl on this process.
    unsafe {
        libc::signal(
            libc::SIGUSR1,
            wake as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
        #[cfg(target_os = "linux")]
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGUSR1);
    }
    let parent = || u32::try_from(unsafe { libc::getppid() }).unwrap_or(0);
    let mut buf = [0u8; 256];
    // The parent-death signal fires on the death of the thread that
    // spawned the guard, too: the parent pid is the check that counts.
    while parent() == owner {
        let mut fd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: polls this process's stdin.
        if unsafe { libc::poll(&raw mut fd, 1, 500) } > 0
            // SAFETY: reads into a stack buffer of its length.
            && unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) } <= 0
        {
            return;
        }
    }
}

#[cfg(target_os = "macos")]
fn drain_stdin() {
    let mut sink = Vec::new();
    let _ = io::Read::read_to_end(&mut io::stdin(), &mut sink);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sleeper() -> Process {
        Command::new("sleep").arg("30").spawn().expect("sleep")
    }

    #[test]
    fn a_record_with_a_live_owner_is_not_orphaned() {
        let me = std::process::id();
        let owner = Proc {
            pid: me,
            start: proc::started(me).expect("own start"),
            role: "test".into(),
        };
        let mut record = Record {
            owner: owner.clone(),
            label: String::new(),
            group: false,
            guard: None,
            children: Vec::new(),
        };
        assert!(!record.orphaned());
        // The same pid with another start time is a reused pid: dead.
        record.owner.start += 1;
        assert!(record.orphaned());
        // A live guard keeps the record its own.
        record.guard = Some(owner);
        assert!(!record.orphaned());
    }

    #[test]
    fn reap_kills_live_children_and_spares_reused_pids() {
        let mut child = sleeper();
        let mut bystander = sleeper();
        let record = Record {
            owner: Proc {
                pid: 999_999_999,
                start: 1,
                role: "test".into(),
            },
            label: String::new(),
            group: false,
            guard: None,
            children: vec![
                Proc {
                    pid: child.id(),
                    start: proc::started(child.id()).expect("child start"),
                    role: "sleep".into(),
                },
                // The bystander's pid with a foreign start: a reuse.
                Proc {
                    pid: bystander.id(),
                    start: 1,
                    role: "sleep".into(),
                },
            ],
        };
        let started = Instant::now();
        reap(&record);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(child.wait().is_ok_and(|status| !status.success()));
        assert!(
            bystander.try_wait().expect("try_wait").is_none(),
            "a reused pid is never signaled"
        );
        let _ = bystander.kill();
        let _ = bystander.wait();
    }

    fn row(pid: u32, parent: u32, group: u32, command: &str) -> Row {
        (pid, parent, group, command.to_owned())
    }

    #[test]
    fn the_plan_walks_root_trees_and_spares_build_daemons() {
        let rows = [
            row(10, 1, 10, "flutter"),
            row(11, 10, 10, "dart frontend_server"),
            row(
                12,
                11,
                10,
                "java org.gradle.launcher.daemon.bootstrap.GradleDaemon",
            ),
            row(13, 12, 10, "KotlinCompileDaemon child"),
            row(20, 1, 20, "runner"),
            row(22, 20, 22, "runner child in its own group"),
            row(30, 1, 30, "bystander"),
        ];
        let mut got = plan(&rows, &[10, 20], &[10, 20], 99);
        got.pids.sort_unstable();
        assert_eq!(got.pids, [10, 11, 20, 22]);
        // Group 10 holds a spared daemon: never signaled whole. Group 20
        // is all targets.
        assert_eq!(got.whole, [20]);
    }

    /// A member of a dartq-made group that is no root's descendant — a
    /// reparented stray, a shell job's `tee`, a process that joined the
    /// group — is never a target, and its group is never signaled whole.
    #[test]
    fn group_members_outside_the_root_trees_are_never_targets() {
        let rows = [
            row(40, 1, 40, "dartq session serve"),
            row(41, 40, 40, "analysis_server"),
            row(42, 1, 40, "tee out.log"),
            row(43, 1, 40, "reparented helper"),
        ];
        let got = plan(&rows, &[41], &[40], 99);
        assert_eq!(got.pids, [41]);
        assert_eq!(got.whole, [0u32; 0]);
        // The reaping process is never its own target.
        assert_eq!(plan(&rows, &[41], &[40], 41).pids, [0u32; 0]);
    }

    /// A real group: a watched leader and a process that joined its group
    /// without descending from it. The reap kills the leader and spares
    /// the joiner.
    #[test]
    fn reap_spares_a_group_member_that_is_no_descendant() {
        use std::os::unix::process::CommandExt as _;
        let mut leader = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("leader");
        let group = i32::try_from(leader.id()).expect("pid");
        let mut joiner = Command::new("sleep")
            .arg("31")
            .process_group(group)
            .spawn()
            .expect("joiner");
        assert_eq!(proc::group_of(joiner.id()), Some(leader.id()));
        let record = Record {
            owner: Proc {
                pid: 999_999_999,
                start: 1,
                role: "test".into(),
            },
            label: String::new(),
            group: false,
            guard: None,
            children: vec![Proc {
                pid: leader.id(),
                start: proc::started(leader.id()).expect("leader start"),
                role: "sleep".into(),
            }],
        };
        reap(&record);
        assert!(leader.wait().is_ok_and(|status| !status.success()));
        assert!(
            joiner.try_wait().expect("try_wait").is_none(),
            "a group member that is no descendant is never signaled"
        );
        let _ = joiner.kill();
        let _ = joiner.wait();
    }

    /// A picked pid whose start no longer matches (a reuse between the
    /// pick and the signal) is skipped, SIGKILL included.
    #[test]
    fn a_signal_rechecks_every_start() {
        let mut live = sleeper();
        let picked = Picked {
            pids: vec![(live.id(), proc::started(live.id()).expect("start") + 1)],
            whole: Vec::new(),
        };
        picked.signal(libc::SIGKILL);
        assert!(live.try_wait().expect("try_wait").is_none());
        let _ = live.kill();
        let _ = live.wait();
    }

    /// Only a dartq-made group is claimed: `lead` in a process its dartq
    /// parent did not start through [`own_group`] records no group.
    #[test]
    fn own_group_marks_the_child() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf %s \"$DARTQ_GUARD_GROUP\""]);
        own_group(&mut command);
        let output = command.output().expect("sh");
        assert_eq!(output.stdout, b"1");
    }

    #[test]
    fn serve_ignores_every_other_invocation() {
        assert_eq!(serve(None), None);
        assert_eq!(serve(Some(std::ffi::OsStr::new("analyze"))), None);
    }
}
