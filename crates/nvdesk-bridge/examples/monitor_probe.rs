//! Monitor enumeration probe: prints every display's rect + primary flag,
//! with Per-Monitor-V2 awareness (same as the daemon) and without.

#![cfg(windows)]

use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MONITORINFO, MONITORINFOEXW, HDC, HMONITOR,
};

struct Ctx {
    dpi_aware: bool,
}

unsafe extern "system" fn callback(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut windows_sys::Win32::Foundation::RECT,
    lparam: isize,
) -> i32 {
    let ctx = &*(lparam as *const Ctx);
    let mut info: MONITORINFOEXW = std::mem::zeroed();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(hmonitor, &mut info.monitorInfo) != 0 {
        let m = &info.monitorInfo;
        println!(
            "[{}] monitor {:?} rect=({},{},{},{}) primary={} device=..{}",
            if ctx.dpi_aware { "aware" } else { "unaware" },
            hmonitor,
            m.rcMonitor.left,
            m.rcMonitor.top,
            m.rcMonitor.right,
            m.rcMonitor.bottom,
            (m.dwFlags & 1) != 0,
            String::from_utf16_lossy(&info.szDevice).trim_end_matches('\0'),
        );
    }
    1
}

fn run(aware: bool) {
    if aware {
        unsafe {
            windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(-4isize as _);
        }
    }
    let ctx = Ctx { dpi_aware: aware };
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            Some(callback),
            &ctx as *const Ctx as isize,
        );
    }
}

fn main() {
    println!("--- DPI-unaware ---");
    run(false);
    println!("--- PerMonitorV2 ---");
    run(true);
}
