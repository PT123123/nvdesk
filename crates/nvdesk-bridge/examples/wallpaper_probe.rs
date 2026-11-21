//! 25H2 wallpaper-layer probe v2 — full-virtual-screen window so ANY exposed
//! desktop pixel decides composition. WorkerW route already ruled out (0x052C
//! spawns nothing on 25H2 layered Progman).
//!   phase A: top-level HWND_BOTTOM, opaque red
//!   phase B: same window + WS_EX_LAYERED alpha 160 (translucency check)

#![cfg(windows)]

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DrawTextW, EndPaint, FillRect, InvalidateRect, SetBkMode,
    SetTextColor, UpdateWindow, PAINTSTRUCT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetClientRect,
    GetSystemMetrics, GetWindowLongPtrW, PostQuitMessage, RegisterClassW, SetLayeredWindowAttributes, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, GWL_EXSTYLE, HWND_BOTTOM,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE,
    SW_SHOW, WINDOW_EX_STYLE, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOPARENTNOTIFY, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
};

static mut PHASE: u32 = 0;

fn phase_color() -> COLORREF {
    match unsafe { PHASE } {
        0 => 40 | 40 << 8 | 220 << 16,  // A: red (BGR)
        _ => 150 | 160 << 8 | 30 << 16, // B: teal
    }
}

fn phase_label() -> &'static str {
    match unsafe { PHASE } {
        0 => "PROBE-A  TOP-LEVEL HWND_BOTTOM (opaque red)",
        _ => "PROBE-B  SAME WINDOW + LAYERED ALPHA 160 (teal)",
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    if msg == WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        let brush = CreateSolidBrush(phase_color());
        FillRect(hdc, &rc, brush);
        SetBkMode(hdc, 1); // TRANSPARENT
        SetTextColor(hdc, 255 | 255 << 8 | 255 << 16);
        let label: Vec<u16> = phase_label().encode_utf16().collect();
        DrawTextW(hdc, label.as_ptr(), label.len() as i32, &mut rc, 0x20 | 0x4);
        EndPaint(hwnd, &ps);
        return 0;
    }
    if msg == WM_TIMER {
        advance_phase(hwnd);
        return 0;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn advance_phase(hwnd: HWND) {
    let next = unsafe { PHASE } + 1;
    unsafe { PHASE = next };
    unsafe {
        if next == 1 {
            // translucency: layered constant alpha on the SAME bottom window
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as WINDOW_EX_STYLE;
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, (ex | WS_EX_LAYERED) as isize);
            SetLayeredWindowAttributes(hwnd, 0, 160, 0x02); // LWA_ALPHA
            let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
            UpdateWindow(hwnd);
        } else {
            PostQuitMessage(0);
            return;
        }
    }
    println!("phase {} active: {}", next, phase_label());
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn main() {
    println!("=== nvdesk 25H2 wallpaper-layer probe v2 ===");
    unsafe {
        SetProcessDpiAwarenessContext(-4isize as _);
    }
    let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    println!("virtual screen: {vx},{vy} {vw}x{vh}");

    unsafe { PHASE = 0 };
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class_name = wide("nvdesk_probe");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name.as_ptr(),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&wc) } == 0 {
        println!("RegisterClassW failed");
        return;
    }
    let hwnd = unsafe {
        CreateWindowExW(
            (WS_EX_TOOLWINDOW | WS_EX_NOPARENTNOTIFY) as WINDOW_EX_STYLE,
            class_name.as_ptr(),
            wide("nvdesk-probe").as_ptr(),
            WS_POPUP | WS_VISIBLE,
            vx,
            vy,
            vw,
            vh,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        println!("CreateWindowExW failed");
        return;
    }
    unsafe {
        SetWindowPos(hwnd, HWND_BOTTOM, vx, vy, vw, vh, SWP_NOACTIVATE);
        ShowWindow(hwnd, SW_SHOW);
        SetTimer(hwnd, 1, 3500, None);
    }
    println!("phase 0 active: {}", phase_label());

    let mut msg = Default::default();
    unsafe {
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    println!("probe done");
}
