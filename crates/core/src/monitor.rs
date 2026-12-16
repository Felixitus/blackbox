//! Detects running games and records one session per play-through.
//!
//! Detection is a plain process list poll: a game runs while any process
//! lives inside its install directory. Nothing is injected into the game,
//! which keeps Blackbox compatible with anti-cheat software.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use sysinfo::{CpuRefreshKind, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::frames;
use crate::i18n;
use crate::load::LoadTracker;
use crate::model::{Game, SessionMetrics, Timestamp};
use crate::store::Store;

/// Polls without a game process before a session is considered over. Covers
/// launchers that exit before the actual game executable starts.
const GRACE_POLLS: u32 = 3;

const ETW_SESSION_NAME: &str = "BlackboxCapture";

/// The game whose install directory contains `exe`, preferring the deepest
/// match when install directories are nested.
pub fn match_game<'a>(exe: &Path, games: &'a [Game]) -> Option<&'a Game> {
    let exe = exe.to_string_lossy().to_lowercase().replace('/', "\\");
    games
        .iter()
        .filter(|g| {
            let dir = g.install_dir.to_lowercase().replace('/', "\\");
            let dir = dir.trim_end_matches('\\');
            !dir.is_empty() && exe.starts_with(dir) && exe[dir.len()..].starts_with('\\')
        })
        .max_by_key(|g| g.install_dir.len())
}

/// Programs that live in game folders but render no frames of the game:
/// crash reporters and anti-cheat launchers or services. They neither start
/// nor keep a session alive and are left out of the capture, so their coming
/// and going does not restart PresentMon.
pub fn is_helper_exe(name: &str) -> bool {
    const EXACT: &[&str] = &[
        "crashpad_handler.exe",
        "crashreportclient.exe",
        "unitycrashhandler32.exe",
        "unitycrashhandler64.exe",
        "start_protected_game.exe",
    ];
    let n = name.to_ascii_lowercase();
    EXACT.contains(&n.as_str())
        || n.ends_with("_be.exe")
        || n.starts_with("beservice")
        || n.starts_with("easyanticheat")
}

/// Ids of the given games that have a process running right now. Helper
/// programs count too: a lingering crash reporter may still hold files.
pub fn running_game_ids(games: &[Game]) -> Result<Vec<String>> {
    let mut sys = System::new().map_err(|e| Error::Other(format!("process list unavailable: {e}")))?;
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
    );
    let mut ids: Vec<String> = sys
        .processes()
        .values()
        .filter_map(|p| p.exe())
        .filter_map(|exe| match_game(exe, games))
        .map(|g| g.id.clone())
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// What the foreground window belonged to at one poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Foreground {
    /// A process of the recorded game.
    Game,
    /// Another program: the player is alt-tabbed.
    Other,
    /// Could not be determined (protected process, no window). Counted as
    /// play time; only a positive "other program" excludes frames.
    Unknown,
}

/// Process id of the foreground window.
#[cfg(windows)]
fn foreground_pid() -> Option<u32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    // SAFETY: both calls take no pointers except the out parameter below,
    // which points to a live local variable.
    unsafe {
        let window = GetForegroundWindow();
        if window.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(window, &mut pid);
        (pid != 0).then_some(pid)
    }
}

#[cfg(not(windows))]
fn foreground_pid() -> Option<u32> {
    None
}

/// Current value of the Windows performance counter in milliseconds: the
/// clock PresentMon uses with `--qpc_time_ms`.
#[cfg(windows)]
pub fn qpc_ms() -> f64 {
    use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut counter, mut frequency) = (0i64, 0i64);
    // SAFETY: both calls only write to the given live locals.
    unsafe {
        QueryPerformanceCounter(&mut counter);
        QueryPerformanceFrequency(&mut frequency);
    }
    if frequency == 0 {
        return 0.0;
    }
    counter as f64 * 1000.0 / frequency as f64
}

#[cfg(not(windows))]
pub fn qpc_ms() -> f64 {
    use std::sync::OnceLock;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

/// Time spans that count as play time, from the foreground samples taken at
/// each poll (`(time in ms, state)`, oldest first). A span between two polls
/// counts unless one of its ends saw another program in the foreground; the
/// time before the first and after the last sample counts unless that sample
/// saw another program.
pub fn foreground_intervals(samples: &[(f64, Foreground)]) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = Vec::new();
    let mut push = |from: f64, to: f64| match out.last_mut() {
        Some(last) if last.1 >= from => last.1 = to,
        _ => out.push((from, to)),
    };
    let Some(first) = samples.first() else {
        return vec![(f64::NEG_INFINITY, f64::INFINITY)];
    };
    if first.1 != Foreground::Other {
        push(f64::NEG_INFINITY, first.0);
    }
    for pair in samples.windows(2) {
        if pair[0].1 != Foreground::Other && pair[1].1 != Foreground::Other {
            push(pair[0].0, pair[1].0);
        }
    }
    let last = samples[samples.len() - 1];
    if last.1 != Foreground::Other {
        push(last.0, f64::INFINITY);
    }
    out
}

/// Keeps PresentMon from outliving Blackbox: every capture process is put
/// into a job object that Windows closes - and whose processes it kills -
/// when Blackbox exits for whatever reason (crash, Task Manager, update).
#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    struct Job(HANDLE);
    // SAFETY: a job handle may be used from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    fn job() -> Option<&'static Job> {
        static JOB: OnceLock<Option<Job>> = OnceLock::new();
        JOB.get_or_init(|| {
            // SAFETY: plain Win32 calls; `info` lives across the call that reads it,
            // and the handle is closed if it cannot be configured.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    CloseHandle(handle);
                    return None;
                }
                Some(Job(handle))
            }
        })
        .as_ref()
    }

    /// Tie `child` to the lifetime of this process.
    pub fn bind(child: &std::process::Child) -> bool {
        let Some(job) = job() else { return false };
        // SAFETY: both handles are valid for the duration of the call.
        unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) != 0 }
    }
}

#[cfg(not(windows))]
mod job {
    pub fn bind(_child: &std::process::Child) -> bool {
        false
    }
}

fn presentmon_command(presentmon: &Path) -> Command {
    let mut cmd = Command::new(presentmon);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Ask PresentMon to end Blackbox's ETW session. A PresentMon process that
/// writes into that session exits once it is gone.
fn terminate_capture_session(presentmon: &Path) {
    let _ = presentmon_command(presentmon)
        .args(["--session_name", ETW_SESSION_NAME])
        .arg("--terminate_existing_session")
        .status();
}

/// Clean up after a run that ended without stopping its capture: end a
/// leftover ETW session (and with it an orphaned PresentMon) and delete raw
/// capture files nobody will read. Call once before monitoring starts.
pub fn cleanup_stale_captures(presentmon: Option<&Path>, capture_dir: &Path) {
    if let Some(pm) = presentmon.filter(|p| p.is_file()) {
        terminate_capture_session(pm);
    }
    let Ok(entries) = std::fs::read_dir(capture_dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_lowercase();
        if name.starts_with("session-") && (name.ends_with(".csv") || name.ends_with(".fg")) {
            match std::fs::remove_file(e.path()) {
                Ok(()) => tracing::info!(file = %name, "stale capture file removed"),
                Err(err) => tracing::warn!(file = %name, error = %err, "stale capture file not removed"),
            }
        }
    }
}

/// A running PresentMon capture. It records only the game's executables;
/// when the game starts another one (launcher -> game), PresentMon is
/// restarted with the extended list and writes the next part.
struct Capture {
    child: Child,
    started: Instant,
    presentmon: PathBuf,
    capture_dir: PathBuf,
    session_id: i64,
    /// CSV files written so far, oldest first; the last one is being written.
    parts: Vec<PathBuf>,
    names: Vec<String>,
}

impl Capture {
    fn start(presentmon: &Path, capture_dir: &Path, session_id: i64, names: &[String]) -> Result<Capture> {
        if !presentmon.is_file() {
            let path = presentmon.display();
            return Err(Error::Capture(crate::tr!(
                "PresentMon nicht gefunden: {path}",
                "PresentMon not found: {path}"
            )));
        }
        std::fs::create_dir_all(capture_dir)?;
        let csv = capture_dir.join(format!("session-{session_id}-0.csv"));
        let child = Self::spawn(presentmon, &csv, names)?;
        Ok(Capture {
            child,
            started: Instant::now(),
            presentmon: presentmon.to_path_buf(),
            capture_dir: capture_dir.to_path_buf(),
            session_id,
            parts: vec![csv],
            names: names.to_vec(),
        })
    }

    fn spawn(presentmon: &Path, csv: &Path, names: &[String]) -> Result<Child> {
        if !crate::system::may_run_presentmon(presentmon) {
            return Err(Error::Capture(
                crate::i18n::t(
                    "PresentMon trägt keine gültige Intel-Signatur und wird mit Administratorrechten nicht gestartet.",
                    "PresentMon has no valid Intel signature and is not started with administrator rights.",
                )
                .into(),
            ));
        }
        let mut cmd = presentmon_command(presentmon);
        cmd.arg("--output_file")
            .arg(csv)
            .args(["--session_name", ETW_SESSION_NAME])
            .arg("--stop_existing_session")
            .arg("--no_console_stats")
            // Blackbox only needs the time between presents. Not tracking GPU,
            // input and display metrics lowers PresentMon's own overhead.
            .args(["--no_track_gpu", "--no_track_input", "--no_track_display"])
            // Time stamps on the performance counter line up with the
            // foreground samples taken by Blackbox itself.
            .arg("--qpc_time_ms");
        // Only the game's own frames: keeps the file small during long sessions.
        for name in names {
            cmd.args(["--process_name", name]);
        }
        let child = cmd.spawn().map_err(|e| {
            Error::Capture(crate::tr!(
                "PresentMon konnte nicht gestartet werden: {e}",
                "PresentMon could not be started: {e}"
            ))
        })?;
        if !job::bind(&child) {
            tracing::warn!("PresentMon could not be tied to Blackbox's lifetime");
        }
        Ok(child)
    }

    /// Whether PresentMon is still running (it exits immediately without
    /// the rights to start an ETW session).
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// End PresentMon and wait until it has flushed its file.
    fn end_process(&mut self) {
        terminate_capture_session(&self.presentmon);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
    }

    /// Continue the capture with another list of executables.
    fn restart(&mut self, names: &[String]) -> Result<()> {
        self.end_process();
        let csv = self.capture_dir.join(format!("session-{}-{}.csv", self.session_id, self.parts.len()));
        self.child = Self::spawn(&self.presentmon, &csv, names)?;
        self.parts.push(csv);
        self.names = names.to_vec();
        Ok(())
    }

    /// Stop the capture and return the CSV parts.
    fn stop(mut self) -> Vec<PathBuf> {
        self.end_process();
        std::mem::take(&mut self.parts)
    }
}

impl Drop for Capture {
    /// A capture that is dropped without `stop` (e.g. after a panic) must not
    /// leave PresentMon running. A leftover ETW session is cleaned up by
    /// `--stop_existing_session` on the next start.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// One foreground sample: performance counter time, time since the capture
/// started (for PresentMon builds without QPC time stamps), state.
#[derive(Debug, Clone, Copy)]
struct ForegroundSample {
    qpc_ms: f64,
    since_start_ms: f64,
    state: Foreground,
}

/// Foreground samples of a session are also appended to this file, so a
/// capture that Blackbox could not finish (killed, PC shut down) can still be
/// evaluated with its foreground filter on the next start.
fn foreground_file(capture_dir: &Path, session_id: i64) -> PathBuf {
    capture_dir.join(format!("session-{session_id}.fg"))
}

fn append_foreground(path: &Path, s: &ForegroundSample) {
    use std::io::Write;
    let state = match s.state {
        Foreground::Game => 'g',
        Foreground::Other => 'o',
        Foreground::Unknown => 'u',
    };
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| writeln!(f, "{} {} {state}", s.qpc_ms, s.since_start_ms));
    if let Err(e) = written {
        tracing::debug!(error = %e, "foreground sample not saved");
    }
}

fn read_foreground(path: &Path) -> Vec<ForegroundSample> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    text.lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            let qpc_ms = it.next()?.parse().ok()?;
            let since_start_ms = it.next()?.parse().ok()?;
            let state = match it.next()? {
                "g" => Foreground::Game,
                "o" => Foreground::Other,
                _ => Foreground::Unknown,
            };
            Some(ForegroundSample { qpc_ms, since_start_ms, state })
        })
        .collect()
}

/// CSV parts `session-<id>-<n>.csv` left in `capture_dir`, in order.
fn capture_parts(capture_dir: &Path, session_id: i64) -> Vec<PathBuf> {
    let prefix = format!("session-{session_id}-");
    let Ok(entries) = std::fs::read_dir(capture_dir) else { return Vec::new() };
    let mut parts: Vec<(u32, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_lowercase();
            let n = name.strip_prefix(&prefix)?.strip_suffix(".csv")?.parse().ok()?;
            Some((n, e.path()))
        })
        .collect();
    parts.sort();
    parts.into_iter().map(|(_, p)| p).collect()
}

/// Foreground spans relative to the first frame of `captured`, or `None`
/// when the capture's time stamps cannot be matched with the samples.
fn foreground_for(captured: &frames::Captured, samples: &[ForegroundSample], parts: usize) -> Option<Vec<(f64, f64)>> {
    let stamps: Vec<(f64, Foreground)> = match captured.time_base {
        frames::TimeBase::Qpc => samples.iter().map(|s| (s.qpc_ms, s.state)).collect(),
        // Without absolute times only a single uninterrupted capture lines up.
        frames::TimeBase::CaptureStart if parts == 1 => samples.iter().map(|s| (s.since_start_ms, s.state)).collect(),
        _ => return None,
    };
    let origin = captured.origin_ms;
    Some(foreground_intervals(&stamps).into_iter().map(|(a, b)| (a - origin, b - origin)).collect())
}

struct Active {
    session_id: i64,
    game: Game,
    exe_names: BTreeSet<String>,
    capture: Option<Capture>,
    capture_note: Option<String>,
    missing_polls: u32,
    load: LoadTracker,
    /// Foreground state per poll.
    foreground: Vec<ForegroundSample>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MonitorEvent {
    SessionStarted { session_id: i64, game: Game, capturing: bool },
    SessionEnded { session_id: i64, game: Game, metrics: Option<SessionMetrics> },
}

pub struct Monitor {
    sys: System,
    games: Vec<Game>,
    active: Option<Active>,
    presentmon: Option<PathBuf>,
    capture_dir: PathBuf,
    min_frames: usize,
    min_active_secs: u64,
    foreground_only: bool,
    ignored: Vec<String>,
}

impl Monitor {
    pub fn new(config: &Config, capture_dir: PathBuf, games: Vec<Game>) -> Result<Monitor> {
        let presentmon = config.resolve_presentmon().map(|s| s.path().to_path_buf());
        Self::with_presentmon(config, capture_dir, games, presentmon)
    }

    /// Like `new`, with an explicit PresentMon (`None` = no frame capture).
    pub fn with_presentmon(
        config: &Config,
        capture_dir: PathBuf,
        games: Vec<Game>,
        presentmon: Option<PathBuf>,
    ) -> Result<Monitor> {
        let mut sys = System::new().map_err(|e| Error::Other(format!("process list unavailable: {e}")))?;
        // sysinfo scales process CPU usage by the number of known CPUs; an
        // empty CPU list would make every process read as 0 %.
        sys.refresh_cpu_list(CpuRefreshKind::nothing());
        let mut monitor = Monitor {
            sys,
            games: Vec::new(),
            active: None,
            presentmon,
            capture_dir,
            min_frames: config.min_frames,
            min_active_secs: config.min_active_secs,
            foreground_only: config.foreground_only,
            ignored: config.ignored_game_ids.clone(),
        };
        monitor.set_games(games);
        Ok(monitor)
    }

    /// Replace the list of known games (after a scan found new installs).
    pub fn set_games(&mut self, mut games: Vec<Game>) {
        games.retain(|g| !self.ignored.contains(&g.id));
        self.games = games;
    }

    pub fn active_game(&self) -> Option<&Game> {
        self.active.as_ref().map(|a| &a.game)
    }

    /// See `cleanup_stale_captures`; only while no session is recorded.
    pub fn cleanup_stale_captures(&self) {
        if self.active.is_none() {
            cleanup_stale_captures(self.presentmon.as_deref(), &self.capture_dir);
        }
    }

    /// Executables of known games that are running right now.
    fn running_game_exes(&mut self) -> Vec<(Game, String)> {
        // CPU usage is computed between two refreshes, so it is refreshed on
        // every poll; sampling it costs next to nothing.
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet).with_cpu(),
        );
        let mut found = Vec::new();
        for process in self.sys.processes().values() {
            let Some(exe) = process.exe() else { continue };
            if let Some(game) = match_game(exe, &self.games) {
                if let Some(name) = exe.file_name().map(|n| n.to_string_lossy().into_owned()) {
                    if !is_helper_exe(&name) {
                        found.push((game.clone(), name));
                    }
                }
            }
        }
        found
    }

    /// Check the process list once and update session state.
    pub fn poll(&mut self, store: &Store, now: Timestamp) -> Result<Vec<MonitorEvent>> {
        let running = self.running_game_exes();
        let mut events = Vec::new();

        let foreground_exe = if self.foreground_only && self.active.is_some() {
            foreground_pid()
                .map(|pid| self.sys.process(sysinfo::Pid::from_u32(pid)).and_then(|p| p.exe()).map(Path::to_path_buf))
        } else {
            None
        };
        let foreground_game: Option<Option<String>> = foreground_exe
            .map(|exe| exe.and_then(|e| match_game(&e, &self.games).map(|g| g.id.clone()).or(Some(String::new()))));

        if let Some(active) = self.active.as_mut() {
            if let Some(capture) = active.capture.as_ref() {
                // None: no window; Some(None): path unknown; Some(Some("")): not a game.
                let state = match &foreground_game {
                    Some(Some(id)) if *id == active.game.id => Foreground::Game,
                    Some(Some(_)) => Foreground::Other,
                    _ => Foreground::Unknown,
                };
                let sample = ForegroundSample {
                    qpc_ms: qpc_ms(),
                    since_start_ms: capture.started.elapsed().as_secs_f64() * 1000.0,
                    state,
                };
                append_foreground(&foreground_file(&self.capture_dir, active.session_id), &sample);
                active.foreground.push(sample);
            }
            // sysinfo reports percent of one core; convert to percent of the whole CPU.
            let cpus = self.sys.cpus().len().max(1) as f64;
            let excluded: Vec<String> = active.exe_names.iter().cloned().collect();
            let names_cpu: Vec<(String, f64)> = self
                .sys
                .processes()
                .values()
                .map(|p| (p.name().to_string_lossy().into_owned(), f64::from(p.cpu_usage()) / cpus))
                .collect();
            active.load.add_sample(names_cpu.iter().map(|(n, c)| (n.as_str(), *c)), &excluded);
            if let Some(capture) = active.capture.as_mut() {
                if !capture.is_alive() {
                    tracing::warn!("PresentMon exited early (administrator rights missing?)");
                    active.capture = None;
                    active.capture_note = Some(i18n::note_presentmon_exited());
                }
            }
            let names: Vec<&String> = running.iter().filter(|(g, _)| g.id == active.game.id).map(|(_, n)| n).collect();
            if names.is_empty() {
                active.missing_polls += 1;
            } else {
                active.missing_polls = 0;
                let before = active.exe_names.len();
                active.exe_names.extend(names.into_iter().cloned());
                // The game started another executable (launcher -> game): the
                // capture must include it.
                if active.exe_names.len() > before {
                    if let Some(capture) = active.capture.as_mut() {
                        let list: Vec<String> = active.exe_names.iter().cloned().collect();
                        tracing::info!(executables = ?list, "capture extended to a new executable");
                        if let Err(e) = capture.restart(&list) {
                            tracing::warn!(error = %e, "capture could not be restarted");
                            active.capture = None;
                            active.capture_note = Some(i18n::note_capture_failed(&e.to_string()));
                        }
                    }
                }
            }
            if active.missing_polls >= GRACE_POLLS {
                events.push(self.end_session(store, now)?);
            }
        }

        if self.active.is_none() {
            if let Some(game) = running.first().map(|(g, _)| g.clone()) {
                // All executables of that game running right now.
                let exes: BTreeSet<String> =
                    running.into_iter().filter(|(g, _)| g.id == game.id).map(|(_, exe)| exe).collect();
                events.push(self.begin_session(store, game, exes, now)?);
            }
        }
        Ok(events)
    }

    fn begin_session(
        &mut self,
        store: &Store,
        game: Game,
        exe_names: BTreeSet<String>,
        now: Timestamp,
    ) -> Result<MonitorEvent> {
        let session_id = store.start_session(&game.id, &game.name, now)?;
        let names: Vec<String> = exe_names.iter().cloned().collect();
        let (capture, capture_note) = match &self.presentmon {
            None => (None, Some(i18n::note_no_presentmon())),
            Some(path) if !path.is_file() => (None, Some(i18n::note_no_presentmon())),
            Some(path) => match Capture::start(path, &self.capture_dir, session_id, &names) {
                Ok(c) => (Some(c), None),
                Err(e) => {
                    tracing::warn!(error = %e, "frame capture unavailable");
                    let msg = match &e {
                        Error::Capture(m) => m.clone(),
                        other => other.to_string(),
                    };
                    (None, Some(i18n::note_capture_failed(&msg)))
                }
            },
        };
        tracing::info!(game = %game.name, session_id, capturing = capture.is_some(), "session started");
        let event = MonitorEvent::SessionStarted { session_id, game: game.clone(), capturing: capture.is_some() };
        self.active = Some(Active {
            session_id,
            game,
            exe_names,
            capture,
            capture_note,
            missing_polls: 0,
            load: LoadTracker::default(),
            foreground: Vec::new(),
        });
        Ok(event)
    }

    fn end_session(&mut self, store: &Store, now: Timestamp) -> Result<MonitorEvent> {
        let active = self.active.take().expect("end_session without active session");
        let mut note = active.capture_note;
        let mut metrics = None;

        if let Some(capture) = active.capture {
            let parts = capture.stop();
            let exe_names: Vec<String> = active.exe_names.iter().cloned().collect();
            match self.evaluate(&parts, &exe_names, &active.foreground) {
                Ok(m) => metrics = Some(m),
                Err(n) => note = Some(n),
            }
            // Raw captures can be hundreds of MB; only the metrics are kept.
            for part in &parts {
                let _ = std::fs::remove_file(part);
            }
        }
        let _ = std::fs::remove_file(foreground_file(&self.capture_dir, active.session_id));

        store.finish_session(active.session_id, now, metrics.as_ref(), note.as_deref())?;
        // Two samples are the minimum for a CPU share; shorter sessions say nothing.
        if active.load.samples() >= 2 {
            store.save_session_load(active.session_id, active.load.samples(), &active.load.finish())?;
        }
        tracing::info!(game = %active.game.name, session_id = active.session_id, has_metrics = metrics.is_some(), "session ended");
        Ok(MonitorEvent::SessionEnded { session_id: active.session_id, game: active.game, metrics })
    }

    /// Figures of a capture, or the session note that explains why there are
    /// none. `exe_names` empty = every application in the files (a capture
    /// that was already limited to the game's executables).
    fn evaluate(
        &self,
        parts: &[PathBuf],
        exe_names: &[String],
        foreground: &[ForegroundSample],
    ) -> std::result::Result<SessionMetrics, String> {
        // A part PresentMon never created (e.g. a failed restart) is skipped.
        let files: Vec<std::fs::File> = parts.iter().filter_map(|p| std::fs::File::open(p).ok()).collect();
        let read = if files.is_empty() {
            Err(Error::Capture(crate::tr!("PresentMon hat keine Aufnahme geschrieben", "PresentMon wrote no capture")))
        } else {
            frames::read_presentmon_parts(files, exe_names)
        };
        let captured = read.map_err(|e| {
            tracing::warn!(error = %e, "capture file unusable");
            i18n::note_unreadable(&e.to_string())
        })?;
        let intervals = if self.foreground_only {
            let iv = foreground_for(&captured, foreground, parts.len());
            if iv.is_none() {
                tracing::warn!(time_base = ?captured.time_base, "capture has no usable time stamps; foreground filter skipped");
            }
            iv
        } else {
            None
        };
        frames::session_metrics(&captured.frames, intervals.as_deref(), self.min_frames, self.min_active_secs as f64)
            .map_err(|little| {
                if little.frames < self.min_frames {
                    i18n::note_too_few_frames(little.frames, self.min_frames)
                } else {
                    i18n::note_too_short(little.active_secs, self.min_active_secs)
                }
            })
    }

    /// Finish sessions a previous run could not end (Blackbox was killed or
    /// the PC shut down while a game ran) from the capture files they left
    /// behind. Call once at start, before `close_dangling_sessions` and
    /// `cleanup_stale_captures`. Returns how many sessions got figures.
    pub fn recover_interrupted(&self, store: &Store) -> Result<usize> {
        if self.active.is_some() {
            return Ok(0);
        }
        let mut recovered = 0;
        for (session_id, started_at) in store.dangling_sessions()? {
            let parts = capture_parts(&self.capture_dir, session_id);
            if parts.is_empty() {
                continue;
            }
            // The session ended when PresentMon last wrote; without a time
            // stamp the start is used, like for any interrupted session.
            let ended_at = parts
                .iter()
                .filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
                .max()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(started_at, |d| (d.as_secs() as Timestamp).max(started_at));
            let fg_path = foreground_file(&self.capture_dir, session_id);
            let foreground = read_foreground(&fg_path);
            let (metrics, note) = match self.evaluate(&parts, &[], &foreground) {
                Ok(m) => (Some(m), i18n::note_recovered()),
                Err(note) => (None, note),
            };
            store.finish_session(session_id, ended_at, metrics.as_ref(), Some(&note))?;
            tracing::info!(
                session_id,
                has_metrics = metrics.is_some(),
                "interrupted session recovered from its capture"
            );
            recovered += usize::from(metrics.is_some());
            for part in &parts {
                let _ = std::fs::remove_file(part);
            }
            let _ = std::fs::remove_file(fg_path);
        }
        Ok(recovered)
    }

    /// End a running session immediately (application shutdown).
    pub fn shutdown(&mut self, store: &Store, now: Timestamp) -> Result<Option<MonitorEvent>> {
        if self.active.is_some() {
            return self.end_session(store, now).map(Some);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(id: &str, dir: &str) -> Game {
        Game { id: id.into(), name: id.into(), install_dir: dir.into(), build_id: "1".into() }
    }

    #[test]
    fn matches_by_install_dir_case_insensitively() {
        let games =
            vec![game("a", r"D:\Steam\steamapps\common\Valheim"), game("b", r"D:\Steam\steamapps\common\Valheim Plus")];
        let hit = |p: &str| match_game(Path::new(p), &games).map(|g| g.id.as_str());
        assert_eq!(hit(r"d:\steam\steamapps\common\valheim\valheim.exe"), Some("a"));
        assert_eq!(hit(r"D:\Steam\steamapps\common\Valheim Plus\bin\game.exe"), Some("b"));
        assert_eq!(hit(r"D:/Steam/steamapps/common/Valheim/sub/x.exe"), Some("a"));
        // A sibling directory sharing the prefix must not match.
        assert_eq!(hit(r"D:\Steam\steamapps\common\ValheimTools\x.exe"), None);
        assert_eq!(hit(r"C:\Windows\explorer.exe"), None);
    }

    #[test]
    fn foreground_samples_become_play_time_spans() {
        use Foreground::{Game, Other, Unknown};
        let (lo, hi) = (f64::NEG_INFINITY, f64::INFINITY);
        // No samples: everything counts.
        assert_eq!(foreground_intervals(&[]), vec![(lo, hi)]);
        // Playing, alt-tabbed between 10 s and 20 s, playing again.
        let samples = [(5_000.0, Game), (10_000.0, Other), (15_000.0, Other), (20_000.0, Game), (25_000.0, Unknown)];
        assert_eq!(foreground_intervals(&samples), vec![(lo, 5_000.0), (20_000.0, hi)]);
        // Started in the background (launcher in front).
        let samples = [(5_000.0, Other), (10_000.0, Game), (15_000.0, Game), (20_000.0, Other)];
        assert_eq!(foreground_intervals(&samples), vec![(10_000.0, 15_000.0)]);
    }

    #[test]
    fn nested_install_dirs_prefer_the_deepest() {
        let games = vec![game("outer", r"D:\Games"), game("inner", r"D:\Games\Inner")];
        let g = match_game(Path::new(r"D:\Games\Inner\run.exe"), &games).unwrap();
        assert_eq!(g.id, "inner");
    }

    #[test]
    fn empty_install_dir_never_matches() {
        let games = vec![game("x", "")];
        assert!(match_game(Path::new(r"C:\a.exe"), &games).is_none());
    }

    /// Uses the test process itself as the "game": its executable lives in
    /// the directory we declare as install dir.
    #[test]
    fn detects_running_process_and_closes_session_after_grace() {
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap().to_string_lossy().into_owned();
        let me = game("test:self", &dir);
        let ignored = game("test:ignored", &dir);
        let store = Store::open_in_memory().unwrap();
        let cfg = Config { ignored_game_ids: vec!["test:ignored".into()], ..Config::default() };
        let tmp = tempfile::tempdir().unwrap();

        // An ignored entry alone never opens a session. No PresentMon here,
        // whatever happens to lie next to the test binary.
        let mut m = Monitor::with_presentmon(&cfg, tmp.path().to_path_buf(), vec![ignored], None).unwrap();
        assert!(m.poll(&store, 100).unwrap().is_empty());

        m.set_games(vec![me.clone()]);
        let events = m.poll(&store, 100).unwrap();
        assert!(matches!(
            &events[..],
            [MonitorEvent::SessionStarted { game, capturing: false, .. }] if game.id == "test:self"
        ));
        assert!(m.poll(&store, 105).unwrap().is_empty()); // still running
        assert_eq!(m.active_game().map(|g| g.id.as_str()), Some("test:self"));

        // The "game" disappears: the session survives the grace period only.
        m.set_games(Vec::new());
        assert!(m.poll(&store, 110).unwrap().is_empty());
        assert!(m.poll(&store, 115).unwrap().is_empty());
        let events = m.poll(&store, 120).unwrap();
        assert!(matches!(&events[..], [MonitorEvent::SessionEnded { metrics: None, .. }]));
        assert!(m.active_game().is_none());

        let sessions = store.sessions(Some("test:self")).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].duration_secs(), Some(20));
        assert_eq!(sessions[0].capture_note.as_deref(), Some("note:no_presentmon"));
        assert_eq!(
            i18n::with_lang(i18n::Lang::De, || i18n::capture_note("note:no_presentmon")),
            "Kein PresentMon gefunden"
        );
    }

    #[test]
    fn missing_presentmon_is_reported_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let err = Capture::start(&dir.path().join("nope.exe"), dir.path(), 1, &[]).err().unwrap();
        assert!(err.to_string().contains("PresentMon"));
    }

    fn sample(qpc_ms: f64, since_start_ms: f64, state: Foreground) -> ForegroundSample {
        ForegroundSample { qpc_ms, since_start_ms, state }
    }

    #[test]
    fn foreground_spans_follow_the_capture_clock() {
        use Foreground::{Game, Other};
        let samples = [sample(10_005_000.0, 5_000.0, Game), sample(10_010_000.0, 10_000.0, Other)];
        let captured = |time_base, origin_ms| frames::Captured { frames: Vec::new(), origin_ms, time_base };

        // QPC: the first frame came at 10 002 000 ms; spans are relative to it.
        let iv = foreground_for(&captured(frames::TimeBase::Qpc, 10_002_000.0), &samples, 3).unwrap();
        assert_eq!(iv, vec![(f64::NEG_INFINITY, 3_000.0)]);
        // Capture-relative times work for a single part only.
        let iv = foreground_for(&captured(frames::TimeBase::CaptureStart, 1_000.0), &samples, 1).unwrap();
        assert_eq!(iv, vec![(f64::NEG_INFINITY, 4_000.0)]);
        assert!(foreground_for(&captured(frames::TimeBase::CaptureStart, 1_000.0), &samples, 2).is_none());
        assert!(foreground_for(&captured(frames::TimeBase::Synthetic, 0.0), &samples, 1).is_none());
    }

    /// Helper run as a separate process by `capture_processes_die_with_blackbox`:
    /// starts a long-running child, ties it to the job (unless told not to)
    /// and exits abruptly.
    #[cfg(windows)]
    #[test]
    fn job_probe_child() {
        let Some(mode) = std::env::var_os("BLACKBOX_JOB_PROBE") else { return };
        let child = Command::new("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        if mode != "nobind" {
            assert!(job::bind(&child), "job binding failed");
        }
        let report = std::env::var_os("BLACKBOX_JOB_PROBE_FILE").expect("report file");
        std::fs::write(report, child.id().to_string()).unwrap();
        std::process::exit(0); // no destructors: like a crash or Task Manager
    }

    /// Runs the probe and returns the child it left behind.
    #[cfg(windows)]
    fn run_probe(mode: &str) -> sysinfo::Pid {
        // The PID travels through a file: a pipe would be inherited by the
        // grandchild and keep this call waiting for it.
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("pid.txt");
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "monitor::tests::job_probe_child", "--test-threads=1"])
            .env("BLACKBOX_JOB_PROBE", mode)
            .env("BLACKBOX_JOB_PROBE_FILE", &report)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "probe failed: {status}");
        let pid: u32 =
            std::fs::read_to_string(&report).expect("probe did not report its child").trim().parse().unwrap();
        sysinfo::Pid::from_u32(pid)
    }

    #[cfg(windows)]
    fn alive_after(pid: sysinfo::Pid, wait: Duration) -> bool {
        let mut sys = System::new().unwrap();
        let deadline = Instant::now() + wait;
        loop {
            sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
            if sys.process(pid).is_none() {
                return false;
            }
            if Instant::now() > deadline {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[cfg(windows)]
    #[test]
    fn capture_processes_die_with_blackbox() {
        // Control: without the job the child survives its parent ...
        let orphan = run_probe("nobind");
        let survived = alive_after(orphan, Duration::from_secs(1));
        let mut sys = System::new().unwrap();
        sys.refresh_processes(ProcessesToUpdate::Some(&[orphan]), true);
        if let Some(p) = sys.process(orphan) {
            p.kill();
        }
        assert!(survived, "control failed: the unbound child ended by itself");
        // ... with the job Windows ends it together with the parent.
        let bound = run_probe("bind");
        assert!(!alive_after(bound, Duration::from_secs(10)), "child outlived its parent");
    }

    #[test]
    fn qpc_clock_advances_in_milliseconds() {
        let a = qpc_ms();
        std::thread::sleep(Duration::from_millis(30));
        let b = qpc_ms();
        assert!(a > 0.0 && b - a >= 25.0 && b - a < 1_000.0, "{a} -> {b}");
    }

    #[test]
    fn helper_programs_are_no_game_processes() {
        for helper in ["crashpad_handler.exe", "ArkAscended_BE.exe", "BEService_x64.exe", "EasyAntiCheat_EOS.exe"] {
            assert!(is_helper_exe(helper), "{helper}");
        }
        for game in ["ArkAscended.exe", "cs2.exe", "Beat Saber.exe", "eldenring.exe"] {
            assert!(!is_helper_exe(game), "{game}");
        }
    }

    /// A capture part in the PresentMon 2.6 QPC layout: `n` frames of `ft` ms
    /// from `start` on the performance counter clock.
    fn write_part(path: &Path, app: &str, start: f64, n: usize, ft: f64) {
        let mut csv = String::from("\u{feff}Application,MsBetweenPresents,CPUStartQPCTimeInMs\n");
        for i in 0..n {
            csv.push_str(&format!("{app},{ft},{}\n", start + i as f64 * ft));
        }
        std::fs::write(path, csv).unwrap();
    }

    #[test]
    fn interrupted_sessions_are_evaluated_from_their_capture() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let store = Store::open_in_memory().unwrap();
        let cfg = Config { min_frames: 100, min_active_secs: 1, ..Config::default() };
        let m = Monitor::with_presentmon(&cfg, dir.to_path_buf(), Vec::new(), None).unwrap();

        // Session 1 was killed mid-game: two parts and its foreground samples.
        // From 20 s on the player was alt-tabbed; those 8 ms frames must not count.
        let killed = store.start_session("steam:1", "Game", 1000).unwrap();
        write_part(&dir.join(format!("session-{killed}-0.csv")), "game.exe", 10_000.0, 2500, 4.0);
        write_part(&dir.join(format!("session-{killed}-1.csv")), "game.exe", 20_000.0, 1000, 8.0);
        for (qpc, state) in [
            (10_000.0, Foreground::Game),
            (15_000.0, Foreground::Game),
            (20_000.0, Foreground::Other),
            (28_000.0, Foreground::Other),
        ] {
            append_foreground(
                &foreground_file(dir, killed),
                &ForegroundSample { qpc_ms: qpc, since_start_ms: qpc - 10_000.0, state },
            );
        }
        // Session 2 left nothing to evaluate.
        let empty = store.start_session("steam:2", "Other", 2000).unwrap();

        assert_eq!(m.recover_interrupted(&store).unwrap(), 1);
        let sessions = store.sessions(None).unwrap();
        let s = sessions.iter().find(|s| s.id == killed).unwrap();
        let metrics = s.metrics.as_ref().expect("figures from the capture");
        assert!((metrics.avg_fps - 250.0).abs() < 1.0, "alt-tab frames excluded: {}", metrics.avg_fps);
        assert_eq!(s.capture_note.as_deref(), Some("note:recovered"));
        assert!(s.ended_at.unwrap() >= 1000);
        // Raw files are gone; the other session is left for close_dangling_sessions.
        assert!(capture_parts(dir, killed).is_empty() && !foreground_file(dir, killed).exists());
        assert_eq!(store.dangling_sessions().unwrap(), vec![(empty, 2000)]);
    }

    #[test]
    fn stale_capture_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("session-7-0.csv"), "x").unwrap();
        std::fs::write(dir.path().join("session-7.fg"), "x").unwrap();
        std::fs::write(dir.path().join("session-8.csv"), "x").unwrap();
        std::fs::write(dir.path().join("fake.cfg"), "x").unwrap();
        cleanup_stale_captures(None, dir.path());
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("fake.cfg")]);
        // A missing folder is fine.
        cleanup_stale_captures(None, &dir.path().join("missing"));
    }
}
