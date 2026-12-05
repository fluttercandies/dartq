//! The pressure monitor and the gate over injected host signals
//! (`DARTQ_MEMORY_PRESSURE`, `DARTQ_MEMORY_AVAILABLE_BYTES`): warn keeps
//! an idle resident, critical releases it on the next sample, and a
//! request at critical gives up at its host bound. One test: the signals
//! are process-wide environment.
#![cfg(unix)]

use std::fs::{self, File};
use std::time::{Duration, Instant, SystemTime};

use dartq_toolchain::ledger::{self, Face, Pressure, Releasable, Request};

const GIB: u64 = 1 << 30;

fn set(name: &str, value: &str) {
    // SAFETY: this binary's only test; no other thread reads the
    // environment while it changes.
    unsafe { std::env::set_var(name, value) };
}

/// Ticks `pressure` for `span` at its own cadence; the labels released.
fn tick_for(pressure: &mut Pressure, span: Duration) -> Vec<String> {
    let end = Instant::now() + span;
    let mut released = Vec::new();
    while Instant::now() < end && released.is_empty() {
        released = pressure.tick(1, 90, false);
        std::thread::sleep(Duration::from_millis(100));
    }
    released
}

#[test]
fn warn_keeps_an_idle_resident_and_critical_releases_it() {
    let dir = tempfile::tempdir().expect("ledger dir");
    set(ledger::DIR_ENV, &dir.path().display().to_string());
    set(ledger::TOTAL_ENV, &(32 * GIB).to_string());
    set(ledger::AVAILABLE_ENV, &(16 * GIB).to_string());
    set(dartq_toolchain::memory::PRESSURE_ENV, "warn");

    // An idle releasable resident: a sleeping child, its busy lock free,
    // quiet for a minute.
    let mut resident = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("sleep");
    let busy = dir.path().join("busy.lock");
    File::create(&busy).expect("busy lock");
    let lease = ledger::acquire(
        Request {
            face: Face::AnalysisServer,
            label: "idle-tree".into(),
            bytes: GIB,
            pid: Some(resident.id()),
            release: Some(Releasable {
                pid: resident.id(),
                busy,
            }),
            slot: false,
            cap: 0,
            sized: true,
            peak_key: None,
            source_bytes: None,
        },
        GIB,
        90,
        Instant::now() + Duration::from_secs(5),
        |_| {},
    )
    .expect("admitted")
    .expect("a lease");
    for entry in fs::read_dir(dir.path()).expect("ledger") {
        let path = entry.expect("entry").path();
        if path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("h-"))
        {
            File::options()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(60)))
                .expect("age the holder");
        }
    }

    let mut pressure = Pressure::default();
    assert!(
        tick_for(&mut pressure, Duration::from_millis(4500)).is_empty(),
        "warn releases nothing"
    );
    assert!(resident.try_wait().expect("try_wait").is_none());
    assert!(pressure.sheds_standby(), "warn sheds the standby");
    assert_eq!(
        pressure.idle_window(Duration::from_mins(15)),
        Duration::from_mins(2),
        "warn shortens the idle window"
    );

    set(dartq_toolchain::memory::PRESSURE_ENV, "critical");
    let started = Instant::now();
    let released = tick_for(&mut pressure, Duration::from_secs(5));
    assert_eq!(released, ["resident analyzer idle-tree"]);
    assert!(
        started.elapsed() <= Duration::from_millis(2500),
        "one sample"
    );
    assert!(!resident.wait().expect("the resident exits").success());
    drop(lease);

    // A request at critical gives up at its host bound, naming why.
    set(ledger::HOST_WAIT_ENV, "1");
    let started = Instant::now();
    let error = ledger::acquire(
        Request {
            face: Face::Analyze,
            label: "wt".into(),
            bytes: GIB,
            pid: None,
            release: None,
            slot: true,
            cap: 0,
            sized: true,
            peak_key: None,
            source_bytes: None,
        },
        GIB,
        90,
        Instant::now() + Duration::from_secs(60),
        |_| {},
    )
    .expect_err("critical admits nothing");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(matches!(error, ledger::Error::Host { .. }), "{error}");
    assert!(ledger::host_short(&error.to_string()));
}
