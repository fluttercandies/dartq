//! `dartq doctor processes`: every dartq-related process on the machine,
//! one JSON line each — the worktree it serves, its role, RSS, how long
//! its resident has been idle, and whether it is an orphan (its owner and
//! the owner's guard are both dead) — and `--kill-orphans` to reap them.
//!
//! The sources are the guard's process records (owners, their guards and
//! the children they watch), the job ledger (which residents are idle and
//! since when), and one `ps` snapshot for RSS and the dartq processes no
//! record names.

use std::io::Write as _;
use std::time::SystemTime;

use clap::{Args, Subcommand};
use dartq_toolchain::{guard, ledger};
use rustc_hash::FxHashSet;

use crate::exit;

#[derive(Args)]
pub(crate) struct DoctorArgs {
    #[command(subcommand)]
    cmd: DoctorFace,
}

#[derive(Subcommand)]
enum DoctorFace {
    /// List every dartq-related process: worktree, role, RSS, idle time,
    /// orphan state — one JSON line each.
    Processes {
        /// Reap the orphans (SIGTERM, then SIGKILL after a second) before
        /// listing what is left.
        #[arg(long)]
        kill_orphans: bool,
    },
}

/// One `ps` row: pid, ppid, RSS bytes, command line.
struct Ps {
    pid: u32,
    ppid: u32,
    rss: u64,
    command: String,
}

/// One listed process.
struct Row<'a> {
    pid: u32,
    ppid: u32,
    role: &'a str,
    label: &'a str,
    owner: Option<u32>,
    rss_bytes: u64,
    idle_secs: Option<u64>,
    orphan: bool,
    command: &'a str,
}

impl Row<'_> {
    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "pid": self.pid,
            "ppid": self.ppid,
            "role": self.role,
            "label": self.label,
            "owner": self.owner,
            "rss_bytes": self.rss_bytes,
            "idle_secs": self.idle_secs,
            "orphan": self.orphan,
            "command": self.command,
        })
    }
}

pub(crate) fn run(args: &DoctorArgs) -> u8 {
    let DoctorFace::Processes { kill_orphans } = args.cmd;
    if kill_orphans {
        for (path, record) in guard::records() {
            if record.orphaned() {
                guard::reap(&record);
                let _ = std::fs::remove_file(path);
            }
        }
    }
    let table = ps();
    let records = guard::records();
    let holders = ledger::holders();
    let now = SystemTime::now();
    // An idle resident's idle time, by the pid that owns its lease.
    let idle = |owner: u32| {
        holders
            .iter()
            .filter(|holder| holder.owner == owner && holder.idle == Some(true))
            .filter_map(|holder| now.duration_since(holder.used).ok())
            .map(|idle| idle.as_secs())
            .min()
    };
    let me = std::process::id();
    let mut listed = FxHashSet::default();
    let mut out = crate::output::Document::default();
    let mut print = |row: &Row<'_>| {
        serde_json::to_writer(&mut out, &row.json()).is_ok() && writeln!(out).is_ok()
    };
    let mut ok = true;
    for (_, record) in &records {
        let orphaned = record.orphaned();
        let owner = record.owner.pid;
        let members = std::iter::once((&record.owner, None))
            .chain(record.guard.iter().map(|guard| (guard, Some(owner))))
            .chain(record.children.iter().map(|child| (child, Some(owner))));
        for (process, parent) in members {
            if !process.alive() || !listed.insert(process.pid) {
                continue;
            }
            let ps = table.iter().find(|row| row.pid == process.pid);
            ok &= print(&Row {
                pid: process.pid,
                ppid: ps.map_or(0, |row| row.ppid),
                role: &process.role,
                label: &record.label,
                owner: parent,
                rss_bytes: ps.map_or(0, |row| row.rss),
                idle_secs: idle(owner),
                orphan: orphaned && parent.is_some(),
                command: ps.map_or("", |row| row.command.as_str()),
            });
        }
    }
    for row in &table {
        if row.pid == me || listed.contains(&row.pid) || !dartq_binary(&row.command) {
            continue;
        }
        ok &= print(&Row {
            pid: row.pid,
            ppid: row.ppid,
            role: role(&row.command),
            label: "",
            owner: None,
            rss_bytes: row.rss,
            idle_secs: idle(row.pid),
            orphan: false,
            command: &row.command,
        });
    }
    if ok {
        exit::CLEAN
    } else {
        exit::INTERNAL_ERROR
    }
}

/// Whether `command` runs a dartq binary (its executable's file name starts
/// with `dartq`).
fn dartq_binary(command: &str) -> bool {
    command
        .split_whitespace()
        .next()
        .and_then(|exe| exe.rsplit('/').next())
        .is_some_and(|name| name.starts_with("dartq"))
}

/// The role of a dartq process no record names, from its command line.
fn role(command: &str) -> &'static str {
    if command.contains(guard::GUARD_ARG) {
        "guard"
    } else if command.contains("--resident-serve") {
        "analyze-daemon"
    } else if command.contains("session serve") {
        "session-daemon"
    } else {
        "dartq"
    }
}

fn ps() -> Vec<Ps> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,rss=,command="])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let mut number = || fields.next()?.parse::<u64>().ok();
            let (pid, ppid, rss) = (number()?, number()?, number()?);
            Some(Ps {
                pid: u32::try_from(pid).ok()?,
                ppid: u32::try_from(ppid).ok()?,
                rss: rss.saturating_mul(1024),
                command: fields.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{dartq_binary, role};

    #[test]
    fn only_dartq_executables_count() {
        assert!(dartq_binary("/opt/homebrew/bin/dartq analyze ."));
        assert!(dartq_binary("dartq-dev test"));
        assert!(!dartq_binary("/bin/zsh -c dartq analyze"));
        assert!(!dartq_binary(""));
    }

    #[test]
    fn unrecorded_roles_read_from_the_command_line() {
        assert_eq!(role("/bin/dartq __guard"), "guard");
        assert_eq!(role("dartq analyze --resident-serve /x"), "analyze-daemon");
        assert_eq!(role("dartq session serve --dir /x"), "session-daemon");
        assert_eq!(role("dartq test"), "dartq");
    }
}
