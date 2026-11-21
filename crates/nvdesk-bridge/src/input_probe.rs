//! Input-latency probe: injects absolute mouse moves via SendInput and times
//! until the cursor position reflects them. Injected moves traverse the same
//! pipeline as real ones (system queue → LL hooks → DWM cursor), so a blocked
//! hook chain or a DWM composition stall shows up directly as latency.
//!
//! Used as a live metric while the video wallpaper runs: the daemon logs the
//! p50/max latency periodically and warns when input degrades.

#![cfg(windows)]

use std::cmp::Ordering as CmpOrdering;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatencyReport {
    pub samples: usize,
    /// Median latency in milliseconds.
    pub p50: f64,
    /// Max latency in milliseconds (SendInput → cursor reflected).
    pub max: f64,
}

const INJECT_TIMEOUT_MS: f64 = 300.0;

fn inject_and_measure(bw: i32, bh: i32, i: usize) -> Option<f64> {
    let i = i as i32;
    let tx = 40 + (i * 37) % (bw - 80);
    let ty = 40 + (i * 53) % (bh - 80);
    let mut input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                dx: (tx as f64 * 65535.0 / (bw - 1).max(1) as f64) as i32,
                dy: (ty as f64 * 65535.0 / (bh - 1).max(1) as f64) as i32,
                mouseData: 0,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let start = std::time::Instant::now();
        if SendInput(1, &mut input, size_of::<INPUT>() as i32) != 1 {
            return None;
        }
        loop {
            let mut pt = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut pt) != 0
                && (pt.x - tx).abs() <= 2
                && (pt.y - ty).abs() <= 2
            {
                return Some(start.elapsed().as_secs_f64() * 1000.0);
            }
            if start.elapsed().as_secs_f64() * 1000.0 > INJECT_TIMEOUT_MS {
                return Some(INJECT_TIMEOUT_MS); // never reflected = fully stalled
            }
            std::thread::yield_now();
        }
    }
}

/// Run `samples` injected moves and report the latency distribution.
/// Runs on a worker thread — never on the LL mouse hook thread itself.
pub fn measure_input_latency(samples: usize) -> Option<LatencyReport> {
    if samples == 0 {
        return None;
    }
    let bw = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let bh = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    if bw < 100 || bh < 100 {
        return None;
    }
    let mut lat: Vec<f64> = Vec::with_capacity(samples);
    for i in 0..samples {
        match inject_and_measure(bw, bh, i) {
            Some(v) => lat.push(v),
            None => return None,
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap_or(CmpOrdering::Equal));
    Some(LatencyReport {
        samples: lat.len(),
        p50: lat[lat.len() / 2],
        max: *lat.last().unwrap_or(&0.0),
    })
}

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// Monitor loop: measures input latency every `interval` and logs it. Warns
/// (and eventually reports failure) when the latency exceeds `warn_ms`.
/// Runs until `shutdown` is set. Intended on its own thread while the video
/// wallpaper runs.
pub fn spawn_input_monitor(
    interval: std::time::Duration,
    warn_ms: f64,
    shutdown: std::sync::Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("nvdesk-input-monitor".into())
        .spawn(move || {
            loop {
                if shutdown.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(report) = measure_input_latency(10) {
                    if report.max > warn_ms {
                        tracing::warn!(
                            p50 = report.p50,
                            max = report.max,
                            "input latency DEGRADED (wallpaper pipeline blocking input)"
                        );
                    } else {
                        tracing::info!(
                            p50 = report.p50,
                            max = report.max,
                            "input latency ok"
                        );
                    }
                }
                // sleep in small steps so shutdown stays responsive
                let deadline = std::time::Instant::now() + interval;
                while std::time::Instant::now() < deadline {
                    if shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        })
        .expect("spawn input monitor")
}

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
