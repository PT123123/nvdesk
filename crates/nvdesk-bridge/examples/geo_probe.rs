//! One-shot geometry probe: per-monitor-DPI-aware (PMv2) view of the desktop
//! windows and one icon, to settle the physical screen mapping for drag tests.
//!
//! ```text
//! cargo run -p nvdesk-bridge --example geo_probe -- <client_x> <client_y>
//! ```

#![cfg(windows)]

fn main() {
    unsafe {
        use windows_sys::Win32::Foundation::{POINT, RECT};
        use windows_sys::Win32::Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, MONITORINFO,
        };
        use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, GetDpiForWindow};
        use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, MapWindowPoints};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FindWindowExW, FindWindowW, GetClientRect, GetWindowRect,
            GetWindowLongPtrW, GWL_STYLE, SetCursorPos,
        };

        // PMv2 before any window work: physical coordinates everywhere.
        let ok = SetProcessDpiAwarenessContext(-4isize as _);
        println!("[geo] SetProcessDpiAwarenessContext(PMv2) = {ok}");

        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let progman = FindWindowW(wide("Progman").as_ptr(), std::ptr::null());
        let def = FindWindowExW(progman, std::ptr::null_mut(), wide("SHELLDLL_DefView").as_ptr(), std::ptr::null());
        let list = FindWindowExW(def, std::ptr::null_mut(), wide("SysListView32").as_ptr(), wide("FolderView").as_ptr());
        let fill = FindWindowW(wide("nvdesk_boxbg").as_ptr(), std::ptr::null());

        let dump = |name: &str, hwnd: windows_sys::Win32::Foundation::HWND| {
            let mut r = RECT::default();
            GetWindowRect(hwnd, &mut r);
            let mut c = RECT::default();
            GetClientRect(hwnd, &mut c);
            let mut pt = POINT { x: 0, y: 0 };
            ClientToScreen(hwnd, &mut pt);
            let dpi = if hwnd.is_null() { 0 } else { GetDpiForWindow(hwnd) };
            println!(
                "[geo] {name}: hwnd={hwnd:?} dpi={dpi} win=({},{})-({},{}) client=({},{})-({},{}) origin_screen=({},{})",
                r.left, r.top, r.right, r.bottom, c.left, c.top, c.right, c.bottom, pt.x, pt.y
            );
        };
        dump("Progman", progman);
        dump("DefView", def);
        dump("SysList", list);
        dump("boxbg", fill);
        if !list.is_null() {
            let style = GetWindowLongPtrW(list, GWL_STYLE) as i32;
            println!("[geo] list style=0x{style:08X} scrollable={} autarrange={}",
                style & 0x1000 != 0, style & 0x100 != 0);
        }

        // Monitor rects in THIS (physical) coordinate space.
        unsafe extern "system" fn cb(
            hmon: windows_sys::Win32::Graphics::Gdi::HMONITOR,
            _hdc: windows_sys::Win32::Graphics::Gdi::HDC,
            _rc: *mut RECT,
            _lp: isize,
        ) -> i32 {
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                println!(
                    "[geo] monitor ({},{})-({},{}) primary={}",
                    mi.rcMonitor.left, mi.rcMonitor.top, mi.rcMonitor.right, mi.rcMonitor.bottom,
                    mi.dwFlags & 1 != 0
                );
            }
            1
        }
        EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(cb), 0);

        // Map one icon client point through the list view into physical screen.
        let args: Vec<i32> = std::env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
        if args.len() == 3 && std::env::args().nth(1).as_deref() == Some("postmove") {
            // args: postmove <index> <x> <y> — proves the live drag follower's
            // POSTED cross-process moves actually relocate an icon.
            let (index, x, y) = (args[0], args[1], args[2]);
            match nvdesk_bridge::icons::IconMover::open() {
                Ok(mut mover) => match mover.post_positions(&[(index, x, y)]) {
                    Ok(n) => println!("[geo] posted {n} position(s)"),
                    Err(error) => println!("[geo] post failed: {error:#}"),
                },
                Err(error) => println!("[geo] mover failed: {error:#}"),
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            if let Ok(snap) = nvdesk_bridge::icons::snapshot_icons() {
                if let Some(icon) = snap.icons.iter().find(|i| i.index == index) {
                    println!(
                        "[geo] after post: #{} ({},{}) {:?}",
                        icon.index, icon.x, icon.y, icon.label
                    );
                }
            }
            return;
        }
        if args.len() == 5 && std::env::args().nth(1).as_deref() == Some("scan") {
            // args: scan x0 y0 x1 y1 step — report every point that hits a
            // card window (useful when user windows cover parts of them).
            let (x0, y0, x1, y1, step) =
                (args[0], args[1], args[2], args[3], args[4].max(1));
            let mut y = y0;
            while y <= y1 {
                let mut x = x0;
                while x <= x1 {
                    let pt = POINT { x, y };
                    let hit = windows_sys::Win32::UI::WindowsAndMessaging::WindowFromPoint(pt);
                    let mut cls = [0u16; 64];
                    windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW(hit, cls.as_mut_ptr(), 64);
                    let len = cls.iter().position(|&c| c == 0).unwrap_or(64);
                    let class = String::from_utf16_lossy(&cls[..len]);
                    if class.starts_with("nvdesk_box") {
                        println!("[geo] ({x},{y}) {class}");
                    }
                    x += step;
                }
                y += step;
            }
            return;
        }
        if args.len() == 4 && std::env::args().nth(1).as_deref() == Some("drag") {
            // args: drag x0 y0 x1 y1 — all PHYSICAL screen px. Verifies the
            // grab point hits the glass card window, then synthesizes a drag.
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                mouse_event, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
            };
            let (x0, y0, x1, y1) = (args[0], args[1], args[2], args[3]);
            let pt = POINT { x: x0, y: y0 };
            let hit = windows_sys::Win32::UI::WindowsAndMessaging::WindowFromPoint(pt);
            let mut cls = [0u16; 64];
            windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW(hit, cls.as_mut_ptr(), 64);
            let len = cls.iter().position(|&c| c == 0).unwrap_or(64);
            let class = String::from_utf16_lossy(&cls[..len]);
            println!("[geo] drag grab ({x0},{y0}) hit hwnd={hit:?} class={class}");
            if !class.starts_with("nvdesk_box") {
                println!("[geo] grab point is not on a card window — aborting");
                return;
            }
            SetCursorPos(x0, y0);
            std::thread::sleep(std::time::Duration::from_millis(150));
            mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0);
            std::thread::sleep(std::time::Duration::from_millis(180));
            for i in 1..=12 {
                let x = x0 + (x1 - x0) * i / 12;
                let y = y0 + (y1 - y0) * i / 12;
                SetCursorPos(x, y);
                std::thread::sleep(std::time::Duration::from_millis(35));
            }
            std::thread::sleep(std::time::Duration::from_millis(260));
            mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
            println!("[geo] drag released at ({x1},{y1})");
            return;
        }
        if args.len() == 2 {
            let (cx, cy) = (args[0], args[1]);
            let mut pt = POINT { x: cx, y: cy };
            let _n = MapWindowPoints(list, std::ptr::null_mut(), &mut pt, 1);
            println!(
                "[geo] icon client ({cx},{cy}) -> physical screen ({},{}) (map offset dx={} dy={})",
                pt.x, pt.y, pt.x - cx, pt.y - cy
            );
        }
    }
}
