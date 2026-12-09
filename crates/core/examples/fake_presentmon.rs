//! Stand-in for PresentMon used by the capture tests.
//!
//! Behaves like the real console tool as far as Blackbox is concerned:
//! * `--output_file PATH --session_name NAME ...` writes a CSV in the
//!   PresentMon 2.6 column layout (with byte order mark) until the session
//!   is terminated; with `--qpc_time_ms` the time column is
//!   `CPUStartQPCTimeInMs` on the performance counter clock, otherwise
//!   `CPUStartTimeInMs` relative to the start,
//! * `--process_name NAME` (repeatable) limits the rows to those programs,
//! * `--session_name NAME --terminate_existing_session` ends that session.
//!
//! Its behaviour is read from `fake.cfg` next to the output file
//! (`app=`, `ft=` frame time in ms, `fail=1` to exit at once). The received
//! arguments are written to `args.txt` in the same folder (`args-N.txt` for
//! later starts of the same capture).
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use blackbox_core::monitor::qpc_ms;

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn arg_values(args: &[String], name: &str) -> Vec<String> {
    args.windows(2).filter(|w| w[0] == name).map(|w| w[1].to_ascii_lowercase()).collect()
}

fn stop_file(session: &str) -> PathBuf {
    std::env::temp_dir().join(format!("fake-presentmon-{session}.stop"))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let session = arg_value(&args, "--session_name").unwrap_or_else(|| "PresentMon".into());

    if args.iter().any(|a| a == "--terminate_existing_session") {
        let _ = fs::write(stop_file(&session), b"stop");
        return;
    }

    let Some(output) = arg_value(&args, "--output_file").map(PathBuf::from) else {
        eprintln!("error: --output_file missing");
        std::process::exit(2);
    };
    let dir = output.parent().unwrap_or(Path::new(".")).to_path_buf();
    let args_file = (0..).map(|i| dir.join(if i == 0 { "args.txt".into() } else { format!("args-{i}.txt") }));
    let args_file = args_file.take(100).find(|p| !p.exists()).unwrap_or_else(|| dir.join("args.txt"));
    let _ = fs::write(args_file, args.join("\n"));

    let cfg = fs::read_to_string(dir.join("fake.cfg")).unwrap_or_default();
    let get = |k: &str| cfg.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).map(str::trim).map(String::from);
    if get("fail").as_deref() == Some("1") {
        eprintln!("error: failed to start trace session (access denied)");
        std::process::exit(5);
    }
    let app = get("app").unwrap_or_else(|| "game.exe".into());
    let ft: f64 = get("ft").and_then(|v| v.parse().ok()).unwrap_or(5.0);
    let only = arg_values(&args, "--process_name");
    let recorded = |name: &str| only.is_empty() || only.contains(&name.to_ascii_lowercase());
    let qpc = args.iter().any(|a| a == "--qpc_time_ms");

    let _ = fs::remove_file(stop_file(&session));
    let mut out = OpenOptions::new().create(true).write(true).truncate(true).open(&output).expect("output file");
    let time_col = if qpc { "CPUStartQPCTimeInMs" } else { "CPUStartTimeInMs" };
    writeln!(
        out,
        "\u{feff}Application,ProcessID,SwapChainAddress,PresentRuntime,SyncInterval,PresentFlags,TimeInMs,MsBetweenSimulationStart,MsBetweenPresents,MsInPresentAPI,MsRenderPresentLatency,{time_col},MsBetweenAppStart,MsCPUBusy,MsCPUWait"
    )
    .unwrap();

    // Frame times advance faster than the wall clock so short tests get
    // enough frames; the stamps stay consistent with the frame times and
    // start on the real clock, as with PresentMon.
    let origin = if qpc { qpc_ms() } else { 0.0 };
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut t = 0.0;
    while Instant::now() < deadline {
        for _ in 0..50 {
            t += ft;
            if recorded(&app) {
                let stamp = origin + t;
                writeln!(
                    out,
                    "{app},4242,0x1A2B,DXGI,0,0,{t:.4},NA,{ft:.4},0.0500,0.0000,{stamp:.4},{ft:.4},{:.4},0.1000",
                    ft * 0.8
                )
                .unwrap();
            }
        }
        // Other programs present frames too; they must not count.
        if recorded("dwm.exe") {
            for _ in 0..5 {
                writeln!(
                    out,
                    "dwm.exe,1000,0x0001,Other,1,0,{t:.4},NA,16.6667,0.0100,0.0000,{:.4},16.6,1.0,15.6",
                    origin + t
                )
                .unwrap();
            }
        }
        out.flush().unwrap();
        if stop_file(&session).exists() {
            let _ = fs::remove_file(stop_file(&session));
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
