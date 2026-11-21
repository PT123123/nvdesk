//! Verify: boxbg window rect + icon cluster distribution.
#![cfg(windows)]

use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowW, GetClassNameW, GetWindowRect, IsWindowVisible,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

static FOUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn main() {
    unsafe {
        let hwnd = FindWindowW(wide("nvdesk_boxbg").as_ptr(), std::ptr::null());
        if hwnd.is_null() {
            println!("boxbg window NOT found");
        } else {
            let mut rc = RECT::default();
            GetWindowRect(hwnd, &mut rc);
            println!(
                "boxbg: rect=({},{})-({},{}) size={}x{} visible={}",
                rc.left, rc.top, rc.right, rc.bottom,
                rc.right - rc.left, rc.bottom - rc.top,
                IsWindowVisible(hwnd) != 0
            );
        }
        unsafe extern "system" fn cb(h: HWND, _lp: LPARAM) -> i32 {
            let mut cls = [0u16; 64];
            GetClassNameW(h, cls.as_mut_ptr(), 64);
            let len = cls.iter().position(|&c| c == 0).unwrap_or(0);
            let want: Vec<u16> = "nvdesk_boxbg".encode_utf16().collect();
            if len == want.len() && cls[..len] == want[..] {
                FOUND.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            1
        }
        EnumWindows(Some(cb), 0);
        println!("class registered: {}", FOUND.load(std::sync::atomic::Ordering::Relaxed));
    }
    match nvdesk_bridge::icons::snapshot_icons() {
        Ok(snap) => {
            let xs: Vec<i32> = snap.icons.iter().map(|i| i.x).collect();
            let ys: Vec<i32> = snap.icons.iter().map(|i| i.y).collect();
            let (mut mn_x, mut mx_x) = (i32::MAX, i32::MIN);
            let (mut mn_y, mut mx_y) = (i32::MAX, i32::MIN);
            let mut in_zone = 0;
            for (&x, &y) in xs.iter().zip(&ys) {
                mn_x = mn_x.min(x);
                mx_x = mx_x.max(x);
                mn_y = mn_y.min(y);
                mx_y = mx_y.max(y);
                if (850..=1200).contains(&x) && y <= 1750 {
                    in_zone += 1;
                }
            }
            println!(
                "icons={} x:[{}..{}] y:[{}..{}] right-zone(850-1200)={}",
                snap.icons.len(),
                mn_x,
                mx_x,
                mn_y,
                mx_y,
                in_zone
            );
        }
        Err(e) => println!("metrics ERR: {e:#}"),
    }
}
