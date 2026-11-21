//! Desktop list-view style diagnosis (view mode bits).
#![cfg(windows)]

use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GetClientRect, GetClassNameW, GetWindowLongPtrW, GWL_STYLE,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn class_of(hwnd: HWND) -> String {
    unsafe {
        let mut cls = [0u16; 64];
        GetClassNameW(hwnd, cls.as_mut_ptr(), 64);
        let len = cls.iter().position(|&c| c == 0).unwrap_or(0);
        String::from_utf16_lossy(&cls[..len])
    }
}

fn main() {
    unsafe {
        // find the DefView host anywhere (Progman or WorkerW)
        let mut host: HWND = std::ptr::null_mut();
        unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> i32 {
            let out = &mut *(lp as *mut HWND);
            let def = FindWindowExW(
                hwnd,
                std::ptr::null_mut(),
                wide("SHELLDLL_DefView").as_ptr(),
                std::ptr::null(),
            );
            if !def.is_null() {
                *out = hwnd;
                return 0;
            }
            1
        }
        EnumWindows(Some(cb), &mut host as *mut _ as LPARAM);
        if host.is_null() {
            println!("no SHELLDLL_DefView host found");
            return;
        }
        println!("host class={}", class_of(host));
        let def = FindWindowExW(host, std::ptr::null_mut(), wide("SHELLDLL_DefView").as_ptr(), std::ptr::null());
        // list under the DefView: match ANY title
        let mut list: HWND = std::ptr::null_mut();
        let mut child: HWND = std::ptr::null_mut();
        loop {
            child = FindWindowExW(def, child, std::ptr::null(), std::ptr::null());
            if child.is_null() {
                break;
            }
            println!("  child: {} title={:?} style=0x{:08X}", class_of(child), {
                let mut t = [0u16; 64];
                windows_sys::Win32::UI::WindowsAndMessaging::GetWindowTextW(child, t.as_mut_ptr(), 64);
                let l = t.iter().position(|&c| c == 0).unwrap_or(0);
                String::from_utf16_lossy(&t[..l])
            }, GetWindowLongPtrW(child, GWL_STYLE) as u32);
            if class_of(child) == "SysListView32" {
                list = child;
            }
        }
        if list.is_null() {
            println!("no SysListView32 under DefView");
            return;
        }
        let style = GetWindowLongPtrW(list, GWL_STYLE) as u32;
        let type_mask = style & 0x0003;
        let mode = match type_mask {
            0 => "LVS_ICON (large/medium icons, free positioning)",
            1 => "LVS_REPORT",
            2 => "LVS_SMALLICON (flow layout)",
            3 => "LVS_LIST (flow layout)",
            _ => "?",
        };
        println!("list style=0x{style:08X} type={type_mask} → {mode}");
        println!(
            "AUTOARRANGE={} ALIGNTOP={}",
            style & 0x0100 != 0,
            style & 0x0008 != 0
        );
        let mut rc = RECT::default();
        GetClientRect(list, &mut rc);
        println!("client={}x{}", rc.right, rc.bottom);
    }
}
