//! Manual end-to-end check against the real PresentMon (not run by default).
//!
//! Needs the bundled PresentMon (`app/src-tauri/vendor/PresentMon.exe`,
//! fetched by the build), capture rights (administrator or "Performance Log
//! Users") and a program that presents frames inside `BLACKBOX_REAL_DIR`
//! (default: the Steam folder, whose web helper renders the Steam window).
//!
//! `cargo test -p blackbox-core --test real_presentmon -- --ignored --nocapture`

use std::path::PathBuf;
use std::time::Duration;

use blackbox_core::config::Config;
use blackbox_core::model::Game;
use blackbox_core::monitor::{Monitor, MonitorEvent};
use blackbox_core::store::Store;

#[test]
#[ignore = "needs the real PresentMon, capture rights and a program that presents frames"]
fn real_presentmon_session() {
    let presentmon = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../app/src-tauri/vendor/PresentMon.exe");
    assert!(presentmon.is_file(), "{} missing", presentmon.display());
    let dir = std::env::var("BLACKBOX_REAL_DIR").unwrap_or_else(|_| r"C:\Program Files (x86)\Steam".into());
    let game = Game { id: "test:real".into(), name: "Real".into(), install_dir: dir, build_id: "1".into() };
    let config = Config { min_frames: 50, min_active_secs: 0, foreground_only: true, ..Config::default() };
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let mut monitor =
        Monitor::with_presentmon(&config, tmp.path().to_path_buf(), vec![game], Some(presentmon)).unwrap();

    let started = monitor.poll(&store, 1).unwrap();
    assert!(matches!(&started[..], [MonitorEvent::SessionStarted { capturing: true, .. }]), "{started:?}");
    for i in 0..12 {
        std::thread::sleep(Duration::from_secs(1));
        assert!(monitor.poll(&store, 2 + i).unwrap().is_empty());
    }
    let ended = monitor.shutdown(&store, 20).unwrap().expect("session ends");
    let MonitorEvent::SessionEnded { session_id, metrics, .. } = ended else { panic!("{ended:?}") };
    let session = store.session(session_id).unwrap().unwrap();
    println!("metrics: {metrics:?}\nnote: {:?}", session.capture_note);
    let leftovers: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(leftovers.is_empty(), "raw captures left behind: {leftovers:?}");
    assert!(metrics.is_some(), "no metrics: {:?}", session.capture_note);
}
