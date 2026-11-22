//! Real-machine probe for the engine's overlay mode (no media, widget layers
//! only — the shell keeps owning the wallpaper):
//!
//! ```text
//! cargo run -p nvdesk-bridge --example overlay_probe [-- <seconds>]
//! ```
//!
//! Set NVDESK_ENGINE_PATH to the engine binary and NVDESK_CAPTURE_VISIBLE=1
//! (the band is excluded from capture by default) before running it.

#![cfg(windows)]

use nvdesk_bridge::abi::{
    NvCmd, NV_ALIGN_TOP_LEFT, NV_ALIGN_TOP_RIGHT, NV_SET_MEDIA, NV_SET_MEDIA_FLAGS_DEMO,
    NV_SET_MEDIA_FLAGS_OVERLAY, NV_TEXT_FEED, NV_WIDGET_CLOCK, NV_WIDGET_STOCKS,
    NV_WIDGET_UPSERT,
};
use nvdesk_bridge::engine_client::EngineClient;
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
        .unwrap_or(30);

    let mut client = EngineClient::new();
    client.ensure_running().expect("engine start");
    println!("[probe] engine at {:?}", client.engine_path());

    // Overlay: no media surface, but the window stays mounted so the widget
    // layers paint on top of the shell wallpaper.
    let mode = std::env::args().nth(2).unwrap_or_else(|| "overlay".into());
    let mut media = NvCmd::new(NV_SET_MEDIA);
    media.flags = match mode.as_str() {
        "demo" => NV_SET_MEDIA_FLAGS_DEMO,
        "none" => 0,
        _ => NV_SET_MEDIA_FLAGS_OVERLAY,
    };
    if mode == "image" {
        let path = std::env::args().nth(3).expect("image path");
        media = NvCmd::new(NV_SET_MEDIA).with_path(path);
    }
    client.send(&media, false).expect("media mode");
    client
        .send(&widget_upsert(NV_WIDGET_CLOCK, true, NV_ALIGN_TOP_RIGHT, 1000), false)
        .expect("clock");
    client
        .send(
            &widget_upsert(NV_WIDGET_STOCKS, true, NV_ALIGN_TOP_LEFT, 1000),
            false,
        )
        .expect("stocks slot");
    let feed = NvCmd::new(NV_TEXT_FEED).with_a([NV_WIDGET_STOCKS, 0, 0, 0]).with_path(
        "贵州茅台 1485.75 ▲1.75%\n上证指数 3533.79 ▼1.23%",
    );
    client.send(&feed, false).expect("stocks feed");
    println!("[probe] overlay mode armed, clock + stocks slot on");

    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    while std::time::Instant::now() < deadline {
        match client.query_stats() {
            Ok(stats) => println!(
                "[probe] hooked={} topology={} frames={} paused=0x{:02x} media={}",
                stats.hooked, stats.topology, stats.frames, stats.paused, stats.media_kind
            ),
            Err(error) => println!("[probe] stats failed: {error}"),
        }
        std::thread::sleep(Duration::from_secs(2));
    }

    // Drop sends NV_EXIT: the engine exits and the band leaves the desktop.
    println!("[probe] done");
}
