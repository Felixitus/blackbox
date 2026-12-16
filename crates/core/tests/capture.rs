//! End-to-end test of a recorded session with a PresentMon stand-in
//! (`examples/fake_presentmon.rs`): game detected -> capture started ->
//! game exits -> capture stopped -> metrics computed and stored.
//!
//! The test process itself plays the "game": its executable lives in the
//! folder declared as the install directory.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use blackbox_core::config::Config;
use blackbox_core::i18n::{capture_note, with_lang, Lang};
use blackbox_core::model::Game;
use blackbox_core::monitor::{Monitor, MonitorEvent};
use blackbox_core::store::Store;

/// Build the stand-in and let Cargo say where it put it: the layout of the
/// target folder differs between Cargo versions.
fn fake_presentmon() -> PathBuf {
    let mut cmd = std::process::Command::new(env!("CARGO"));
    cmd.args(["build", "-p", "blackbox-core", "--example", "fake_presentmon", "--message-format=json"]);
    if !cfg!(debug_assertions) {
        cmd.arg("--release");
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "fake_presentmon could not be built: {}", String::from_utf8_lossy(&out.stderr));
    let path = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|m| m["target"]["name"] == "fake_presentmon")
        .find_map(|m| m["executable"].as_str().map(PathBuf::from))
        .expect("cargo reported no executable for fake_presentmon");
    assert!(path.is_file(), "{} is missing", path.display());
    path
}

struct Scenario {
    _dir: tempfile::TempDir,
    captures: PathBuf,
    monitor: Monitor,
    store: Store,
}

fn scenario(cfg_lines: &str) -> Scenario {
    let exe = std::env::current_exe().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let captures = dir.path().join("captures");
    fs::create_dir_all(&captures).unwrap();
    fs::write(captures.join("fake.cfg"), cfg_lines.replace("{exe}", &exe.file_name().unwrap().to_string_lossy()))
        .unwrap();
    // The test process is not a foreground window and plays only briefly.
    let config = Config {
        presentmon_path: Some(fake_presentmon()),
        min_frames: 200,
        min_active_secs: 0,
        foreground_only: false,
        ..Config::default()
    };
    let game = Game {
        id: "test:self".into(),
        name: "Testspiel".into(),
        install_dir: exe.parent().unwrap().to_string_lossy().into_owned(),
        build_id: "1".into(),
    };
    let monitor = Monitor::new(&config, captures.clone(), vec![game]).unwrap();
    Scenario { _dir: dir, captures, monitor, store: Store::open_in_memory().unwrap() }
}

/// Let the "game" disappear and poll through the grace period.
fn end(s: &mut Scenario, t0: i64) -> MonitorEvent {
    s.monitor.set_games(Vec::new());
    let mut last = Vec::new();
    for i in 0..3 {
        last = s.monitor.poll(&s.store, t0 + i).unwrap();
    }
    assert_eq!(last.len(), 1, "session should end after the grace period");
    last.remove(0)
}

// Both scenarios share the fixed ETW session name, so they run one after
// the other inside a single test.
#[test]
fn capture_pipeline_with_presentmon_stand_in() {
    // Elevated (e.g. on CI runners), only an Intel-signed PresentMon may run,
    // so the unsigned stand-in must be refused and the pipeline cannot run.
    if blackbox_core::system::is_elevated() {
        let mut s = scenario("app={exe}\nft=4.0\n");
        let started = s.monitor.poll(&s.store, 1000).unwrap();
        assert!(
            matches!(&started[..], [MonitorEvent::SessionStarted { capturing: false, .. }]),
            "an unsigned PresentMon must not start elevated: {started:?}"
        );
        eprintln!("elevated: unsigned stand-in refused as expected, capture pipeline skipped");
        return;
    }
    // --- normal session: 4 ms per frame = 250 FPS ---
    // A busy background program runs meanwhile; it must show up as load.
    // Load counts as a share of the whole CPU and one busy loop fills one
    // core, so many-core machines get several (processes of one name add up).
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut burners: Vec<_> = (0..cores.div_ceil(25))
        .map(|_| {
            std::process::Command::new("powershell")
                .args(["-NoProfile", "-Command", "$e=(Get-Date).AddSeconds(15); while((Get-Date) -lt $e){}"])
                .spawn()
                .unwrap()
        })
        .collect();
    std::thread::sleep(Duration::from_millis(1200));
    let mut s = scenario("app={exe}\nft=4.0\n");
    let started = s.monitor.poll(&s.store, 1000).unwrap();
    assert!(
        matches!(&started[..], [MonitorEvent::SessionStarted { capturing: true, .. }]),
        "capture must start: {started:?}"
    );
    // Poll like the app does (it waits seconds between polls); CPU usage is
    // only computed when enough time passed since the previous refresh.
    for i in 1..=4 {
        std::thread::sleep(Duration::from_millis(350));
        assert!(s.monitor.poll(&s.store, 1000 + i).unwrap().is_empty(), "still playing");
    }

    let MonitorEvent::SessionEnded { metrics: Some(m), session_id, .. } = end(&mut s, 1010) else {
        panic!("session must end with metrics");
    };
    assert!((m.avg_fps - 250.0).abs() < 0.5, "avg {}", m.avg_fps);
    assert!((m.p1_low_fps - 250.0).abs() < 0.5, "dwm.exe frames must be ignored");
    assert!(m.frames >= 200);

    let stored = s.store.session(session_id).unwrap().unwrap();
    assert_eq!(stored.metrics, Some(m));
    assert_eq!(stored.capture_note, None);
    assert!(stored.load_samples.is_some(), "background load is sampled during the session");
    let load = s.store.session_load(session_id).unwrap();
    for b in &mut burners {
        let _ = b.kill();
        let _ = b.wait();
    }
    let ps = load.iter().find(|p| p.name.eq_ignore_ascii_case("powershell.exe"));
    assert!(ps.is_some_and(|p| p.avg_cpu >= 1.0), "busy background program not measured: {load:?}");
    assert!(
        load.iter().all(|p| !p.name.to_lowercase().starts_with("capture")),
        "the game itself is never background load"
    );

    // The raw capture is deleted, the arguments match the real tool.
    let leftovers: Vec<_> = fs::read_dir(&s.captures)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("session-"))
        .collect();
    assert!(leftovers.is_empty(), "raw captures left behind: {leftovers:?}");
    let args = fs::read_to_string(s.captures.join("args.txt")).unwrap();
    for expected in [
        "--output_file",
        "--session_name",
        "BlackboxCapture",
        "--stop_existing_session",
        "--no_track_gpu",
        "--qpc_time_ms",
    ] {
        assert!(args.lines().any(|l| l == expected), "missing argument {expected}: {args}");
    }
    // Only the game's own executable is recorded.
    let exe_name = std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().into_owned();
    let lines: Vec<&str> = args.lines().collect();
    assert!(
        lines.windows(2).any(|w| w[0] == "--process_name" && w[1].eq_ignore_ascii_case(&exe_name)),
        "capture not limited to the game: {args}"
    );

    // --- PresentMon without rights: exits at once ---
    let mut s = scenario("fail=1\n");
    let started = s.monitor.poll(&s.store, 2000).unwrap();
    assert!(matches!(&started[..], [MonitorEvent::SessionStarted { capturing: true, .. }]));
    std::thread::sleep(Duration::from_millis(500));
    s.monitor.poll(&s.store, 2005).unwrap();
    let MonitorEvent::SessionEnded { metrics: None, session_id, .. } = end(&mut s, 2010) else {
        panic!("session must end without metrics");
    };
    let note = s.store.session(session_id).unwrap().unwrap().capture_note.unwrap();
    let note = with_lang(Lang::De, || capture_note(&note));
    assert!(note.contains("vorzeitig beendet"), "{note}");

    // --- too short to judge ---
    let mut s = scenario("app={exe}\nft=4.0\n");
    let cfg = Config {
        presentmon_path: Some(fake_presentmon()),
        min_frames: 1_000_000,
        min_active_secs: 0,
        foreground_only: false,
        ..Config::default()
    };
    let game = Game {
        id: "test:self".into(),
        name: "Testspiel".into(),
        install_dir: std::env::current_exe().unwrap().parent().unwrap().to_string_lossy().into_owned(),
        build_id: "1".into(),
    };
    s.monitor = Monitor::new(&cfg, s.captures.clone(), vec![game]).unwrap();
    s.monitor.poll(&s.store, 3000).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let MonitorEvent::SessionEnded { metrics: None, session_id, .. } = end(&mut s, 3010) else {
        panic!("too few frames must give no metrics");
    };
    let note = s.store.session(session_id).unwrap().unwrap().capture_note.unwrap();
    assert!(with_lang(Lang::En, || capture_note(&note)).starts_with("Too few frames"), "{note}");
    assert!(with_lang(Lang::De, || capture_note(&note)).contains("Zu wenige Frames"), "{note}");
}
