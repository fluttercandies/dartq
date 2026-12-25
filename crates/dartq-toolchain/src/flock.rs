//! Advisory file locks (`flock(2)` on unix) that release when their
//! guard drops, whatever else the process is doing.
//!
//! A flock belongs to the open file description, not the descriptor, and
//! closing a file releases it only once every duplicate is closed. A
//! child spawned by any thread holds a duplicate of every descriptor —
//! close-on-exec ones too — from its fork until its exec, so a lock left
//! to the close stays held in that window and a peer reads a released
//! lock as taken. [`Flock`](crate::flock::Flock) unlocks before the close
//! (`LOCK_UN` releases the description's lock for every duplicate at
//! once), and [`is_free`](crate::flock::is_free) lets go of a probe's
//! lock the same way. Every flock in dartq goes through this module;
//! clippy's `disallowed_methods` bans the raw calls.
#![allow(clippy::disallowed_methods)]

use std::fs::{File, TryLockError};
use std::io;
use std::time::{Duration, Instant};

/// A held lock on its file, unlocked when dropped.
#[derive(Debug)]
pub struct Flock(File);

impl Flock {
    /// Takes `file`'s lock exclusively, waiting for it.
    ///
    /// # Errors
    ///
    /// The lock call's failure.
    pub fn lock(file: File) -> io::Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }

    /// Takes `file`'s lock shared, waiting for it.
    ///
    /// # Errors
    ///
    /// The lock call's failure.
    pub fn lock_shared(file: File) -> io::Result<Self> {
        file.lock_shared()?;
        Ok(Self(file))
    }

    /// Takes `file`'s lock exclusively without waiting: `None` while
    /// another holds it.
    ///
    /// # Errors
    ///
    /// The lock call's failure other than contention.
    pub fn try_lock(file: File) -> io::Result<Option<Self>> {
        Self::wait(file, Instant::now(), Duration::ZERO)
    }

    /// Takes `file`'s lock exclusively, retrying every `poll` until
    /// `deadline`: `None` when it is still held then.
    ///
    /// # Errors
    ///
    /// The lock call's failure other than contention.
    pub fn wait(file: File, deadline: Instant, poll: Duration) -> io::Result<Option<Self>> {
        retry(file, deadline, poll, false)
    }

    /// [`Self::wait`] for a shared hold.
    ///
    /// # Errors
    ///
    /// The lock call's failure other than contention.
    pub fn wait_shared(file: File, deadline: Instant, poll: Duration) -> io::Result<Option<Self>> {
        retry(file, deadline, poll, true)
    }

    /// The locked file.
    #[must_use]
    pub fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for Flock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Whether no one holds `file`'s lock. A probe that takes it lets it go
/// before returning.
///
/// # Errors
///
/// The lock call's failure other than contention.
pub fn is_free(file: &File) -> io::Result<bool> {
    let taken = attempt(file, false)?;
    if taken {
        file.unlock()?;
    }
    Ok(taken)
}

fn retry(file: File, deadline: Instant, poll: Duration, shared: bool) -> io::Result<Option<Flock>> {
    loop {
        if attempt(&file, shared)? {
            return Ok(Some(Flock(file)));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(poll);
    }
}

/// One non-blocking attempt: `Ok(false)` while a conflicting hold exists
/// or a signal interrupted the call.
fn attempt(file: &File, shared: bool) -> io::Result<bool> {
    let tried = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    match tried {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) if error.kind() == io::ErrorKind::Interrupted => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A lock released while other threads spawn children is free to the
    /// next descriptor at once: the spawns' descriptor copies, which a
    /// close would have left holding it, do not keep it.
    #[test]
    fn a_released_lock_is_free_at_once_while_children_spawn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.lock");
        File::create(&path).expect("lock file");
        let stop = Arc::new(AtomicBool::new(false));
        let spawners: Vec<_> = (0..4)
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut spawned = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        std::process::Command::new("/usr/bin/true")
                            .status()
                            .expect("spawn");
                        spawned += 1;
                    }
                    spawned
                })
            })
            .collect();
        let rounds = std::env::var("DARTQ_FLOCK_ROUNDS")
            .ok()
            .and_then(|rounds| rounds.parse().ok())
            .unwrap_or(20_000);
        let mut stale = 0u32;
        for round in 0..rounds {
            let file = File::open(&path).expect("open");
            let held = if round % 2 == 0 {
                Flock::lock(file)
            } else {
                Flock::lock_shared(file)
            };
            drop(held.expect("lock"));
            let probe = File::open(&path).expect("open");
            if !is_free(&probe).expect("probe") {
                stale += 1;
            }
            // The probe let go: another descriptor takes it at once.
            let taken = Flock::try_lock(File::open(&path).expect("open")).expect("try");
            if taken.is_none() {
                stale += 1;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let spawned: u64 = spawners.into_iter().map(|t| t.join().expect("join")).sum();
        assert!(spawned > 0, "children spawned during the rounds");
        assert_eq!(
            stale, 0,
            "{stale} of {rounds} rounds read a released lock as held"
        );
    }

    #[test]
    fn a_held_lock_excludes_and_waits_bound() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.lock");
        let held = Flock::lock(File::create(&path).expect("lock file")).expect("lock");
        let probe = File::open(&path).expect("open");
        assert!(!is_free(&probe).expect("probe"));
        let shared = Flock::wait_shared(
            File::open(&path).expect("open"),
            Instant::now(),
            Duration::ZERO,
        );
        assert!(
            shared.expect("try").is_none(),
            "an exclusive hold refuses a shared one"
        );
        drop(held);
        let a = Flock::try_lock(File::open(&path).expect("open"));
        assert!(a.expect("try").is_some());
    }
}
