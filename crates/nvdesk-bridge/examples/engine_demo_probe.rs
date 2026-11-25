//! Engine-band visibility probe: sends NV_SET_MEDIA with the DEMO flag so the
//! engine plays its animated gradient in the raised band. If the gradient
//! shows on the desktop, the band's placement is fine and the video issue is
//! media-side; if nothing shows, the band sits below the DWM wallpaper.

#![cfg(windows)]

use nvdesk_bridge::abi::{NV_SET_MEDIA, NV_SET_MEDIA_FLAGS_DEMO};
use nvdesk_bridge::engine_client::EngineClient;

fn main() {
    let mut engine = EngineClient::new();
    let mut cmd = nvdesk_bridge::abi::NvCmd::new(NV_SET_MEDIA);
    cmd.flags |= NV_SET_MEDIA_FLAGS_DEMO;
    match engine.send(&cmd, false) {
        Ok(_) => println!("demo command sent — watch the desktop for 5s"),
        Err(error) => println!("send failed: {error:#}"),
    }
    std::thread::sleep(std::time::Duration::from_secs(5));
    println!("done");
}
