//! Multi-monitor desktop shell topology probe (read-only).
//!
//! Prints every desktop icon host the organizer can see: host/list HWND,
//! monitor index + rect, DPI, icon count, and the lattice flow the icons
//! currently sit on. Used to settle whether Windows keeps one icon list view
//! per monitor (multi-monitor arrangement) or only one for the whole desktop.
//!
//! ```text
//! cargo run -p nvdesk-bridge --example shell_hosts_probe
//! ```

#![cfg(windows)]

use nvdesk_bridge::icons::{desktop_hosts, snapshot_list};
use windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext;

fn main() {
    unsafe {
        SetProcessDpiAwarenessContext(-4isize as _);
    }
    let hosts = desktop_hosts();
    println!("desktop hosts: {}", hosts.len());
    for h in &hosts {
        println!(
            "host={:?} list={:?} monitor={} dpi={} rect=({},{})-({},{})",
            h.host, h.list, h.monitor, h.dpi, h.rect.0, h.rect.1, h.rect.2, h.rect.3
        );
        match snapshot_list(h.list) {
            Ok(s) => {
                let (w, hh) = s.client;
                println!(
                    "    icons={} spacing={:?} lattice={:?} client={}x{} origin_screen={:?}",
                    s.icons.len(),
                    s.spacing,
                    s.lattice,
                    w,
                    hh,
                    s.client_origin_screen
                );
            }
            Err(error) => println!("    snapshot failed: {error:#}"),
        }
    }
}
