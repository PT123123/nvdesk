//! Real-machine probe for the lyrics chain (run against an already-running
//! wallpaper-engine):
//!
//! ```text
//! cargo run -p nvdesk-bridge --example lyrics_probe [-- <seconds>]
//! ```
//!
//! Connects to the engine pipe, turns on the clock + lyrics widgets, spawns
//! the SMTC→LRCLIB lyrics service, and prints what SMTC sees. Play any
//! SMTC-capable player (网易云/QQ音乐/Edge/mpv…) to exercise the chain.

#![cfg(windows)]

use nvdesk_bridge::abi::{
    NvCmd, NV_ALIGN_BOTTOM_CENTER, NV_ALIGN_TOP_RIGHT, NV_WIDGET_CLOCK, NV_WIDGET_LYRICS,
    NV_WIDGET_UPSERT,
};
use nvdesk_bridge::engine_client::EngineClient;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn widget_upsert(kind: i32, enabled: bool, align: i32, scale: u32) -> NvCmd {
    let mut cmd = NvCmd::new(NV_WIDGET_UPSERT);
    cmd.a[0] = kind;
    cmd.a[1] = enabled as i32;
    cmd.a[2] = align;
    cmd.rgba = scale;
    cmd
}

fn main() {
    let seconds: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);

    tracing_subscriber::fmt()
        .with_target(false)
        .with_max_level(tracing::Level::DEBUG)
        .init();

    let engine = Arc::new(Mutex::new(EngineClient::new()));
    {
        // Optional: the daemon may own the engine's single-client pipe — then
        // this probe only listens to SMTC and the daemon's own lyrics service
        // does the feeding.
        let mut e = engine.lock().expect("engine lock");
        if e.ensure_running().is_ok() {
            let _ = e.send(&widget_upsert(NV_WIDGET_CLOCK, true, NV_ALIGN_TOP_RIGHT, 1000), false);
            let _ = e.send(&widget_upsert(NV_WIDGET_LYRICS, true, NV_ALIGN_BOTTOM_CENTER, 1000), false);
            // ABI v4: generic text widget (weather etc.) — feeds once so the
            // layer is visibly alive without any network dependency.
            let _ = e.send(&widget_upsert(nvdesk_bridge::abi::NV_WIDGET_TEXT, true, 1, 1000), false);
            let mut feed =
                NvCmd::new(nvdesk_bridge::abi::NV_TEXT_FEED)
                    .with_path("天气测试  晴\n23.4°C   湿度 42%   风 8.2 km/h");
            feed.a[0] = 0;
            let _ = e.send(&feed, false);
            println!("[probe] engine connected, widgets enabled");
        } else {
            println!("[probe] engine pipe unavailable (daemon owns it?) — SMTC-only probe");
        }
    }
    println!("probing SMTC for {seconds}s — play something!");

    let options = Arc::new(Mutex::new(nvdesk_bridge::lyrics::LyricsOptions {
        enabled: true,
        offset_ms: 0,
    }));
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let http = reqwest::Client::new();
    nvdesk_bridge::lyrics::spawn_service(http, engine.clone(), options, cancel.clone());

    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager;
    let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
        .expect("RequestAsync call");
    let manager = loop {
        use windows_future::AsyncStatus;
        match manager.Status().expect("op status") {
            AsyncStatus::Completed => break manager.GetResults().expect("manager"),
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    };

    while std::time::Instant::now() < deadline {
        let sessions = manager.GetSessions().expect("sessions");
        let n = sessions.Size().unwrap_or(0);
        if n == 0 {
            println!("[probe] no SMTC sessions");
        }
        for i in 0..n {
            let Ok(s) = sessions.GetAt(i) else { continue };
            let app = s.SourceAppUserModelId().map(|a| a.to_string_lossy()).unwrap_or_default();
            let status = s
                .GetPlaybackInfo()
                .ok()
                .and_then(|p| p.PlaybackStatus().ok())
                .map(|st| format!("{st:?}"))
                .unwrap_or_default();
            let props = {
                use windows_future::AsyncStatus;
                match s.TryGetMediaPropertiesAsync() {
                    Ok(op) => loop {
                        match op.Status().expect("prop status") {
                            AsyncStatus::Completed => break op.GetResults().ok(),
                            AsyncStatus::Started => std::thread::sleep(Duration::from_millis(20)),
                            _ => break None,
                        }
                    },
                    Err(_) => None,
                }
            };
            let (title, artist) = props
                .map(|p| {
                    (
                        p.Title().map(|t| t.to_string_lossy()).unwrap_or_default(),
                        p.Artist().map(|a| a.to_string_lossy()).unwrap_or_default(),
                    )
                })
                .unwrap_or_default();
            println!("[probe] {app} | {status} | {artist} — {title}");
        }
        std::thread::sleep(Duration::from_secs(2));
    }

    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    // widgets off + clear
    if let Ok(mut e) = engine.lock() {
        let _ = e.send(&widget_upsert(NV_WIDGET_CLOCK, false, NV_ALIGN_TOP_RIGHT, 1000), false);
        let _ = e.send(&widget_upsert(NV_WIDGET_LYRICS, false, NV_ALIGN_BOTTOM_CENTER, 1000), false);
        let _ = e.send(&NvCmd::new(nvdesk_bridge::abi::NV_LYRIC_CLEAR), false);
    }
    println!("[probe] done");
}
