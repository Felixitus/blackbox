//! Frame time statistics and PresentMon CSV import.
//!
//! A session is not judged by the plain average over everything PresentMon
//! saw: menus, loading screens and time spent alt-tabbed run at completely
//! different frame rates and would make sessions incomparable. Instead:
//!
//! 1. only frames presented while the game was in the foreground count,
//! 2. the capture is cut into 10-second windows,
//! 3. the *typical* windows (frame rate within a band around the median
//!    window) form the gameplay phase all figures are computed from.
//!
//! Long sessions hold millions of frames, so a frame is stored compactly
//! (two `f32`, time relative to the first frame) and the statistics are
//! computed in two passes without copying the frames.

use std::collections::{HashMap, HashSet};
use std::io::Read;

use crate::error::{Error, Result};
use crate::model::SessionMetrics;

/// Frames longer than this are treated as loading screens / alt-tab pauses
/// and ignored, so they do not dominate the percentiles.
pub const MAX_PLAUSIBLE_FRAMETIME_MS: f64 = 1000.0;

/// Length of one analysis window.
pub const WINDOW_MS: f64 = 10_000.0;

/// Windows whose frame rate lies within `median / BAND ..= median * BAND`
/// count as gameplay; menus (capped) and loading screens fall outside.
pub const TYPICAL_BAND: f64 = 2.5;

/// A frame is a stutter when it takes at least this long ...
pub const STUTTER_MIN_MS: f64 = 25.0;
/// ... and this many times the median frame time of the gameplay phase.
pub const STUTTER_FACTOR: f64 = 3.0;

/// One presented frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    /// Time since the first frame of the capture (`Captured::origin_ms`), in milliseconds.
    pub t_ms: f32,
    /// Time since the previous frame, in milliseconds.
    pub ft_ms: f32,
}

impl Frame {
    pub fn new(t_ms: f64, ft_ms: f64) -> Frame {
        Frame { t_ms: t_ms as f32, ft_ms: ft_ms as f32 }
    }
}

/// What the time stamps of a capture refer to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeBase {
    /// Windows performance counter in milliseconds (`--qpc_time_ms`): the
    /// same clock as `monitor::qpc_ms`, so foreground samples line up exactly.
    Qpc,
    /// Milliseconds since PresentMon started.
    CaptureStart,
    /// No time column: the running sum of frame times (gaps are lost).
    Synthetic,
}

/// The frames of one application from one or more CSV parts.
#[derive(Debug, Clone, PartialEq)]
pub struct Captured {
    pub frames: Vec<Frame>,
    /// Time stamp of the first frame in the time base of the CSV.
    pub origin_ms: f64,
    pub time_base: TimeBase,
}

/// Why a capture yields no metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TooLittle {
    pub frames: usize,
    pub active_secs: f64,
}

/// Value at quantile `q` (0..=1) of an ascending sorted slice (nearest rank).
fn quantile(sorted: &[f32], q: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    let rank = (q * sorted.len() as f64).ceil() as usize;
    f64::from(sorted[rank.clamp(1, sorted.len()) - 1])
}

/// Whether `t` lies in one of the sorted, non-overlapping `intervals`.
fn in_intervals(t: f64, intervals: &[(f64, f64)]) -> bool {
    // Index of the first interval starting after `t`; the one before it is
    // the only candidate.
    let i = intervals.partition_point(|(from, _)| *from <= t);
    i > 0 && t < intervals[i - 1].1
}

fn window_of(f: &Frame) -> i64 {
    (f64::from(f.t_ms) / WINDOW_MS).floor() as i64
}

/// Compute session metrics.
///
/// `foreground` lists the time spans (ms relative to the first frame, sorted)
/// in which the game was the foreground window; `None` means "unknown, count
/// everything" (imported captures). Fails when fewer than `min_frames` frames
/// or less than `min_active_secs` of gameplay remain.
pub fn session_metrics(
    frames: &[Frame],
    foreground: Option<&[(f64, f64)]>,
    min_frames: usize,
    min_active_secs: f64,
) -> std::result::Result<SessionMetrics, TooLittle> {
    let usable = |f: &Frame| {
        let ft = f64::from(f.ft_ms);
        ft.is_finite()
            && ft > 0.0
            && ft <= MAX_PLAUSIBLE_FRAMETIME_MS
            && f.t_ms.is_finite()
            && foreground.is_none_or(|iv| in_intervals(f64::from(f.t_ms), iv))
    };
    let too_little = |frames: usize, ms: f64| TooLittle { frames, active_secs: ms / 1000.0 };

    // Pass 1: frame rate per window. Windows that are less than half filled
    // (start, end, mostly in the background) are too noisy to classify.
    let mut windows: HashMap<i64, (usize, f64)> = HashMap::new();
    for f in frames.iter().filter(|f| usable(f)) {
        let w = windows.entry(window_of(f)).or_insert((0, 0.0));
        w.0 += 1;
        w.1 += f64::from(f.ft_ms);
    }
    if windows.is_empty() {
        return Err(too_little(0, 0.0));
    }
    let mut rates: Vec<(i64, f64)> = windows
        .iter()
        .filter(|(_, (_, sum))| *sum >= WINDOW_MS / 2.0)
        .map(|(id, (n, sum))| (*id, *n as f64 * 1000.0 / sum))
        .collect();

    // Captures shorter than a window are judged as a whole.
    let typical: Option<HashSet<i64>> = if rates.is_empty() {
        None
    } else {
        rates.sort_by(|a, b| a.1.total_cmp(&b.1));
        let median = rates[rates.len() / 2].1;
        Some(
            rates
                .iter()
                .filter(|(_, fps)| *fps >= median / TYPICAL_BAND && *fps <= median * TYPICAL_BAND)
                .map(|(id, _)| *id)
                .collect(),
        )
    };

    // Pass 2: frame times of the gameplay phase only.
    let mut ft: Vec<f32> = frames
        .iter()
        .filter(|f| usable(f) && typical.as_ref().is_none_or(|keep| keep.contains(&window_of(f))))
        .map(|f| f.ft_ms)
        .collect();
    let total_ms: f64 = ft.iter().map(|v| f64::from(*v)).sum();
    if ft.len() < min_frames.max(1) || total_ms / 1000.0 < min_active_secs {
        return Err(too_little(ft.len(), total_ms));
    }
    ft.sort_by(|a, b| a.total_cmp(b));
    let median = quantile(&ft, 0.5);
    let stutter_limit = STUTTER_MIN_MS.max(median * STUTTER_FACTOR);
    let stutters = ft.iter().rev().take_while(|v| f64::from(**v) > stutter_limit).count();

    Ok(SessionMetrics {
        frames: ft.len() as u64,
        avg_fps: ft.len() as f64 * 1000.0 / total_ms,
        p1_low_fps: 1000.0 / quantile(&ft, 0.99),
        p01_low_fps: 1000.0 / quantile(&ft, 0.999),
        median_frametime_ms: median,
        stutters_per_min: stutters as f64 / (total_ms / 60_000.0),
        active_secs: total_ms / 1000.0,
    })
}

/// Frames from plain frame times (no time stamps, no foreground data).
pub fn frames_from_frametimes(frametimes_ms: &[f64]) -> Vec<Frame> {
    let mut t = 0.0;
    frametimes_ms
        .iter()
        .map(|ft| {
            let frame = Frame::new(t, *ft);
            if ft.is_finite() && *ft > 0.0 {
                t += ft;
            }
            frame
        })
        .collect()
}

/// Metrics of an imported capture: everything counts as foreground and
/// there is no minimum play time.
pub fn metrics_from_frametimes(frametimes_ms: &[f64], min_frames: usize) -> Option<SessionMetrics> {
    session_metrics(&frames_from_frametimes(frametimes_ms), None, min_frames, 0.0).ok()
}

/// Time columns in order of preference: `(name, factor to ms, base)`.
///
/// PresentMon 2.6 writes `CPUStartQPCTimeInMs` with `--qpc_time_ms`,
/// otherwise `CPUStartTimeInMs`; 2.0–2.2 wrote `CPUStartTime` (ms) and 1.x
/// `TimeInSeconds`. (2.6 also labels a millisecond column `TimeInSeconds`
/// in QPC mode, which is why the QPC column must win.)
const TIME_COLUMNS: &[(&str, f64, TimeBase)] = &[
    ("CPUStartQPCTimeInMs", 1.0, TimeBase::Qpc),
    ("CPUStartTimeInMs", 1.0, TimeBase::CaptureStart),
    ("CPUStartTime", 1.0, TimeBase::CaptureStart),
    ("TimeInMs", 1.0, TimeBase::CaptureStart),
    ("TimeInSeconds", 1000.0, TimeBase::CaptureStart),
];

#[derive(Default)]
struct AppFrames {
    frames: Vec<Frame>,
    origin: Option<f64>,
    /// Running time for captures without a time column.
    running: f64,
}

/// Read the frames of one application from a PresentMon CSV.
///
/// If `exe_names` is non-empty only rows of those applications are used;
/// among the candidates the application with the most frames wins (a game
/// and its launcher may both present frames).
pub fn read_presentmon_frames<R: Read>(reader: R, exe_names: &[String]) -> Result<Captured> {
    read_presentmon_parts(std::iter::once(reader), exe_names)
}

/// Like `read_presentmon_frames` for a capture split into several files
/// (PresentMon is restarted when the game starts another executable). The
/// parts must use absolute time stamps (`TimeBase::Qpc`) to line up.
pub fn read_presentmon_parts<R: Read>(parts: impl IntoIterator<Item = R>, exe_names: &[String]) -> Result<Captured> {
    let wanted: Vec<String> = exe_names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let mut per_app: HashMap<String, AppFrames> = HashMap::new();
    let mut base: Option<TimeBase> = None;

    for reader in parts {
        let mut csv = csv::ReaderBuilder::new().flexible(true).from_reader(reader);
        let headers = csv.headers()?.clone();
        // A UTF-8 byte order mark may precede the first header.
        let find = |name: &str| {
            headers.iter().position(|h| h.trim_start_matches('\u{feff}').trim().eq_ignore_ascii_case(name))
        };
        let app_col = find("Application").ok_or_else(|| Error::Capture("CSV has no `Application` column".into()))?;
        let ft_col = find("MsBetweenPresents")
            .or_else(|| find("FrameTime"))
            .ok_or_else(|| Error::Capture("CSV has neither `MsBetweenPresents` nor `FrameTime`".into()))?;
        let time_col = TIME_COLUMNS.iter().find_map(|(name, factor, b)| find(name).map(|c| (c, *factor, *b)));
        let part_base = time_col.map_or(TimeBase::Synthetic, |(_, _, b)| b);
        // Parts of one capture share a time base; the weakest one decides.
        base = Some(match (base, part_base) {
            (None, b) => b,
            (Some(TimeBase::Qpc), TimeBase::Qpc) => TimeBase::Qpc,
            (Some(TimeBase::Synthetic), _) | (_, TimeBase::Synthetic) => TimeBase::Synthetic,
            _ => TimeBase::CaptureStart,
        });

        for record in csv.records() {
            let Ok(record) = record else {
                continue; // a truncated last line is expected when capture is stopped
            };
            let (Some(app), Some(ft)) = (record.get(app_col), record.get(ft_col)) else {
                continue;
            };
            let app = app.trim().to_ascii_lowercase();
            if !wanted.is_empty() && !wanted.contains(&app) {
                continue;
            }
            let Ok(ft) = ft.trim().parse::<f64>() else { continue };
            let entry = per_app.entry(app).or_default();
            let stamped =
                time_col.and_then(|(c, factor, _)| record.get(c)?.trim().parse::<f64>().ok().map(|t| t * factor));
            let t = stamped.unwrap_or(entry.running);
            let origin = *entry.origin.get_or_insert(t);
            entry.frames.push(Frame::new(t - origin, ft));
            if ft.is_finite() && ft > 0.0 {
                entry.running += ft;
            }
        }
    }

    let best = per_app.into_values().max_by_key(|a| a.frames.len()).unwrap_or_default();
    Ok(Captured {
        frames: best.frames,
        origin_ms: best.origin.unwrap_or(0.0),
        time_base: base.unwrap_or(TimeBase::Synthetic),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `secs` seconds at a constant frame time, appended to `frames`.
    fn phase(frames: &mut Vec<Frame>, secs: f64, ft_ms: f64) {
        let mut t = frames.last().map_or(0.0, |f| f64::from(f.t_ms) + f64::from(f.ft_ms));
        let end = t + secs * 1000.0;
        while t < end {
            frames.push(Frame::new(t, ft_ms));
            t += ft_ms;
        }
    }

    #[test]
    fn steady_60_fps() {
        let ft = vec![1000.0 / 60.0; 6000];
        let m = metrics_from_frametimes(&ft, 1000).unwrap();
        assert!((m.avg_fps - 60.0).abs() < 0.01);
        assert!((m.p1_low_fps - 60.0).abs() < 0.01);
        assert_eq!(m.stutters_per_min, 0.0);
        assert_eq!(m.frames, 6000);
        assert!((m.active_secs - 100.0).abs() < 0.1);
    }

    #[test]
    fn stutters_lower_the_lows_but_barely_the_average() {
        // 10 ms frames, every 50th takes 40 ms.
        let ft: Vec<f64> = (0..10_000).map(|i| if i % 50 == 0 { 40.0 } else { 10.0 }).collect();
        let m = metrics_from_frametimes(&ft, 1000).unwrap();
        assert!(m.avg_fps > 90.0 && m.avg_fps < 100.0);
        assert!((m.p1_low_fps - 25.0).abs() < 0.01);
        assert!(m.stutters_per_min > 100.0);
    }

    #[test]
    fn high_frame_rates_do_not_count_normal_frames_as_stutter() {
        // 500 FPS with frames of up to 6 ms: fast, not stuttering.
        let ft: Vec<f64> = (0..60_000).map(|i| if i % 20 == 0 { 6.0 } else { 2.0 }).collect();
        let m = metrics_from_frametimes(&ft, 1000).unwrap();
        assert_eq!(m.stutters_per_min, 0.0);
        // A real 30 ms hitch still counts.
        let ft: Vec<f64> = (0..60_000).map(|i| if i % 5000 == 0 { 30.0 } else { 2.0 }).collect();
        assert!(metrics_from_frametimes(&ft, 1000).unwrap().stutters_per_min > 1.0);
    }

    #[test]
    fn menus_and_loading_do_not_distort_the_gameplay_figures() {
        let mut frames = Vec::new();
        phase(&mut frames, 60.0, 1000.0 / 60.0); // menu, capped at 60 FPS
        phase(&mut frames, 300.0, 4.0); // match at 250 FPS
        phase(&mut frames, 30.0, 100.0); // loading screen at 10 FPS
        phase(&mut frames, 300.0, 4.0); // next match
        let m = session_metrics(&frames, None, 1000, 300.0).unwrap();
        assert!((m.avg_fps - 250.0).abs() < 1.0, "avg {}", m.avg_fps);
        assert!((m.p1_low_fps - 250.0).abs() < 1.0);
        assert!((m.active_secs - 600.0).abs() < 15.0, "gameplay time {}", m.active_secs);
    }

    #[test]
    fn only_foreground_time_counts() {
        let mut frames = Vec::new();
        phase(&mut frames, 120.0, 5.0); // playing at 200 FPS
        phase(&mut frames, 600.0, 50.0); // minimized for ten minutes, throttled to 20 FPS
        phase(&mut frames, 240.0, 5.0); // playing again
                                        // Without foreground data the throttled time dominates ...
        let naive = session_metrics(&frames, None, 1000, 0.0).unwrap();
        assert!(naive.avg_fps < 25.0);
        // ... with it only the play time is judged.
        let foreground = [(0.0, 120_000.0), (720_000.0, 960_000.0)];
        let m = session_metrics(&frames, Some(&foreground), 1000, 300.0).unwrap();
        assert!((m.avg_fps - 200.0).abs() < 1.0, "avg {}", m.avg_fps);
        assert!((m.active_secs - 360.0).abs() < 15.0);
    }

    #[test]
    fn interval_lookup_handles_edges_and_open_ends() {
        let iv = [(f64::NEG_INFINITY, 10.0), (20.0, 30.0), (40.0, f64::INFINITY)];
        for (t, inside) in
            [(-5.0, true), (10.0, false), (15.0, false), (20.0, true), (29.9, true), (35.0, false), (1e9, true)]
        {
            assert_eq!(in_intervals(t, &iv), inside, "t = {t}");
        }
        assert!(!in_intervals(1.0, &[]));
    }

    #[test]
    fn too_little_play_time_gives_no_metrics() {
        let mut frames = Vec::new();
        phase(&mut frames, 120.0, 5.0);
        let err = session_metrics(&frames, None, 1000, 300.0).unwrap_err();
        assert!((err.active_secs - 120.0).abs() < 1.0);
        assert!(session_metrics(&frames, Some(&[]), 1000, 0.0).is_err());
        assert!(session_metrics(&[], None, 0, 0.0).is_err());
    }

    #[test]
    fn ignores_implausible_frames_and_enforces_minimum() {
        let mut ft = vec![10.0; 500];
        ft.push(30_000.0); // loading screen
        ft.push(f64::NAN);
        ft.push(-1.0);
        let m = metrics_from_frametimes(&ft, 100).unwrap();
        assert_eq!(m.frames, 500);
        assert!(metrics_from_frametimes(&ft, 1000).is_none());
        assert!(metrics_from_frametimes(&[], 0).is_none());
    }

    #[test]
    fn long_sessions_keep_millisecond_precision() {
        // Six hours of play: relative f32 times must still separate windows.
        let mut frames = Vec::new();
        phase(&mut frames, 6.0 * 3600.0, 4.0);
        let m = session_metrics(&frames, None, 1000, 300.0).unwrap();
        assert!((m.avg_fps - 250.0).abs() < 0.5, "avg {}", m.avg_fps);
        assert!((m.active_secs - 6.0 * 3600.0).abs() < 20.0);
    }

    #[test]
    fn reads_v1_csv_and_picks_requested_app() {
        let data = "Application,ProcessID,TimeInSeconds,MsBetweenPresents\n\
                    game.exe,1,0.010,10.0\n\
                    Game.exe,1,0.022,12.0\n\
                    chrome.exe,2,0.016,16.0\n\
                    chrome.exe,2,0.032,16.0\n\
                    chrome.exe,2,0.048,16.0\n";
        let c = read_presentmon_frames(data.as_bytes(), &["GAME.EXE".to_string()]).unwrap();
        assert_eq!(c.frames, vec![Frame::new(0.0, 10.0), Frame::new(12.0, 12.0)]);
        assert_eq!(c.origin_ms, 10.0);
        assert_eq!(c.time_base, TimeBase::CaptureStart);
        // Without a filter the busiest application wins.
        assert_eq!(read_presentmon_frames(data.as_bytes(), &[]).unwrap().frames.len(), 3);
    }

    #[test]
    fn reads_v2_csv_and_tolerates_truncation() {
        let data = "Application,ProcessID,SwapChainAddress,CPUStartTime,FrameTime\n\
                    game.exe,1,0x1,100.5,8.3\n\
                    game.exe,1,0x1,108.8,NA\n\
                    game.exe,1,0x1,117.3,8.5\n\
                    game.exe,1";
        let c = read_presentmon_frames(data.as_bytes(), &[]).unwrap();
        assert_eq!(c.frames.len(), 2);
        assert!((c.frames[1].t_ms - 16.8).abs() < 1e-3);
        assert_eq!(c.time_base, TimeBase::CaptureStart);
    }

    #[test]
    fn csv_without_time_column_gets_running_time() {
        let data = "Application,MsBetweenPresents\ngame.exe,10\ngame.exe,20\ngame.exe,5\n";
        let c = read_presentmon_frames(data.as_bytes(), &[]).unwrap();
        let times: Vec<f32> = c.frames.iter().map(|f| f.t_ms).collect();
        assert_eq!(times, vec![0.0, 10.0, 30.0]);
        assert_eq!(c.time_base, TimeBase::Synthetic);
    }

    /// Header and rows as written by the real PresentMon 2.6.0 (with a byte
    /// order mark). Its time column is `CPUStartTimeInMs`, or with
    /// `--qpc_time_ms` `CPUStartQPCTimeInMs` next to a millisecond column
    /// misleadingly named `TimeInSeconds`.
    #[test]
    fn reads_real_presentmon_2_6_layouts() {
        let default = "\u{feff}Application,ProcessID,SwapChainAddress,PresentRuntime,SyncInterval,PresentFlags,TimeInMs,MsBetweenSimulationStart,MsBetweenPresents,MsInPresentAPI,MsRenderPresentLatency,CPUStartTimeInMs,MsBetweenAppStart,MsCPUBusy,MsCPUWait\n\
            game.exe,27516,0x19685F70670,DXGI,0,0,116.6369,NA,32.10880000000000,0.40870000000000,0.00000000000000,84.8327,32.2129,31.8042,0.4087\n\
            game.exe,27516,0x19685F70670,DXGI,0,0,149.8214,NA,33.18450000000000,0.31940000000000,0.00000000000000,117.0456,33.0952,32.7758,0.3194\n";
        let c = read_presentmon_frames(default.as_bytes(), &["game.exe".into()]).unwrap();
        assert_eq!(c.time_base, TimeBase::CaptureStart);
        assert!((c.origin_ms - 84.8327).abs() < 1e-9);
        assert!((c.frames[1].t_ms - 32.2129).abs() < 1e-3);

        let qpc = "\u{feff}Application,ProcessID,SwapChainAddress,PresentRuntime,SyncInterval,PresentFlags,TimeInSeconds,MsBetweenSimulationStart,MsBetweenPresents,MsInPresentAPI,MsRenderPresentLatency,CPUStartQPCTimeInMs,MsBetweenAppStart,MsCPUBusy,MsCPUWait\n\
            game.exe,27516,0x19685F70670,DXGI,0,0,83.3544,NA,32.70170000000000,0.34640000000000,0.00000000000000,10386214.9905,32.7386,32.3922,0.3464\n\
            game.exe,27516,0x19685F70670,DXGI,0,0,116.7034,NA,33.34900000000000,0.37000000000000,0.00000000000000,10386247.7291,33.3726,33.0026,0.3700\n";
        let c = read_presentmon_frames(qpc.as_bytes(), &[]).unwrap();
        assert_eq!(c.time_base, TimeBase::Qpc);
        assert!((c.origin_ms - 10_386_214.990_5).abs() < 1e-6);
        assert!((c.frames[1].t_ms - 32.7386).abs() < 1e-3);
    }

    #[test]
    fn parts_of_one_capture_are_joined_on_the_qpc_clock() {
        let head = "Application,MsBetweenPresents,CPUStartQPCTimeInMs\n";
        let a = format!("{head}launcher.exe,16,5000\nlauncher.exe,16,5016\n");
        let b = format!("{head}game.exe,4,9000\ngame.exe,4,9004\ngame.exe,4,9008\n");
        let c = format!("{head}game.exe,4,12000\n");
        let names = ["launcher.exe".to_string(), "game.exe".to_string()];
        let got = read_presentmon_parts([a.as_bytes(), b.as_bytes(), c.as_bytes()], &names).unwrap();
        assert_eq!(got.time_base, TimeBase::Qpc);
        assert_eq!(got.origin_ms, 9000.0);
        let times: Vec<f32> = got.frames.iter().map(|f| f.t_ms).collect();
        assert_eq!(times, vec![0.0, 4.0, 8.0, 3000.0]);
        // A part without absolute times downgrades the whole capture.
        let plain = "Application,MsBetweenPresents\ngame.exe,4\n";
        let mixed = read_presentmon_parts([b.as_bytes(), plain.as_bytes()], &names).unwrap();
        assert_eq!(mixed.time_base, TimeBase::Synthetic);
    }

    #[test]
    fn rejects_csv_without_required_columns() {
        assert!(read_presentmon_frames("a,b\n1,2\n".as_bytes(), &[]).is_err());
    }
}
