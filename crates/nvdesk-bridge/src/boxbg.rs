//! Organizer panel backgrounds (格子背景): a top-level HWND_BOTTOM layered
//! window that paints translucent rounded panels BEHIND the real desktop
//! icons. The 25H2 probe (examples/wallpaper_probe.rs) proved this window
//! class composes on the layered-Progman topology where the WorkerW route is
//! dead — panels sit above the DWM wallpaper, below Progman/icons, and below
//! every normal window.
//!
//! Performance model (报告 §性能): paint-on-dirty only. No per-frame
//! rendering, no IPC stream, no polling — the window sits silently until a
//! layout change (`show`) or a display change (`reassert`).
//!
//! Threading: Win32 destroys every window a thread owns when the thread
//! exits (measured: a window created on the transient arrange thread vanished
//! the moment that thread finished). The window therefore lives on a
//! dedicated worker thread that blocks on a command channel and never exits;
//! painting is immediate (`GetDC` + `FillRgn` + `DrawTextW` + `ValidateRect`)
//! so no message pump is needed.

#![cfg(windows)]

use crate::organizer::Panel;
use anyhow::{anyhow, Result};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, HDC, CombineRgn, CreateFontW, CreateRoundRectRgn, CreateSolidBrush, DeleteObject,
    DrawTextW, EndPaint, FillRgn, FrameRgn, InvalidateRect, SelectObject, SetBkMode,
    SetTextColor, SetWindowRgn, UpdateWindow, PAINTSTRUCT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, PeekMessageW, PM_REMOVE, RegisterClassW,
    SetLayeredWindowAttributes, SetWindowPos, ShowWindow, TranslateMessage, HWND_BOTTOM,
    SWP_NOACTIVATE, SW_HIDE, SW_SHOWNA, WINDOW_EX_STYLE, WM_PAINT, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_NOPARENTNOTIFY, WS_EX_TOOLWINDOW, WS_POPUP,
};

const CLASS_NAME: &str = "nvdesk_boxbg";
/// iOS-style frosted glass: a light fill at ~65% opacity. The absolute alpha
/// is uniform (LWA_ALPHA), so the fill must be light — the old near-black
/// #1E2530 at 78% read as a black slab over the wallpaper.
const ALPHA: u8 = 165;
const RADIUS: i32 = 18;

/// What WM_PAINT renders: panel rects RELATIVE to the window + origin, kept
/// in a static so the window procedure can repaint without a channel round
/// trip (the region change invalidates the surface asynchronously and the
/// system's own WM_PAINT must be able to reproduce the pixels — a manual
/// paint-only approach lost them, measured).
struct PaintInfo {
    origin: (i32, i32),
    panels: Vec<(i32, i32, i32, i32)>, // window-relative rects
    titles: Vec<Option<String>>,       // None = no room for the title strip
}

static PAINT_STATE: Mutex<Option<PaintInfo>> = Mutex::new(None);

enum BgCmd {
    Show(Vec<Panel>),
    Hide,
}

static CMD_TX: OnceLock<Mutex<Sender<BgCmd>>> = OnceLock::new();

/// Show (or refresh) the panel backgrounds for one layout.
pub fn show(panels: &[Panel]) -> Result<()> {
    send(BgCmd::Show(panels.to_vec()))
}

/// Hide the panel window (icon restore is the caller's business).
pub fn hide() {
    let _ = send(BgCmd::Hide);
}

/// Watchdog: re-bottom + repaint after display changes / Explorer restarts.
/// Cheap enough for the shell's 2s monitor poll.
pub fn reassert(panels: &[Panel]) {
    let _ = send(BgCmd::Show(panels.to_vec()));
}

fn send(cmd: BgCmd) -> Result<()> {
    let tx = worker();
    tx.send(cmd).map_err(|_| anyhow!("boxbg worker thread is gone"))
}

fn worker() -> std::sync::MutexGuard<'static, Sender<BgCmd>> {
    let lock = CMD_TX.get_or_init(|| {
        let (tx, rx) = channel::<BgCmd>();
        std::thread::Builder::new()
            .name("nvdesk-boxbg".into())
            .spawn(move || worker_loop(rx))
            .expect("spawn boxbg thread");
        Mutex::new(tx)
    });
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

fn worker_loop(rx: std::sync::mpsc::Receiver<BgCmd>) {
    unsafe {
        SetProcessDpiAwarenessContext(-4isize as _);
    }
    let mut state: Option<HWND> = None;
    loop {
        // commands first (non-blocking)
        let mut dirty = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                BgCmd::Show(panels) => {
                    if let Err(error) = show_on_worker(&mut state, &panels) {
                        tracing::warn!(error = %error, "boxbg show failed");
                    }
                    dirty = true;
                }
                BgCmd::Hide => {
                    if let Some(hwnd) = &state {
                        unsafe { ShowWindow(*hwnd, SW_HIDE) };
                    }
                }
            }
        }
        if dirty {
            // force the synchronous repaint now that the paint state is set
            if let Some(hwnd) = &state {
                unsafe {
                    let _ = InvalidateRect(*hwnd, std::ptr::null(), 0);
                    UpdateWindow(*hwnd);
                }
            }
        }
        // pump the window's messages — without a pump the region change
        // invalidates the surface and nothing ever recomposes it
        let mut msg = Default::default();
        unsafe {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
}

fn show_on_worker(state: &mut Option<HWND>, panels: &[Panel]) -> Result<()> {
    // The desktop shell (Progman/DefView) must be alive: painting panels over
    // a dead shell only adds more black to an already black desktop. When the
    // shell is missing, keep the window hidden; the 2s watchdog re-asserts it
    // once Explorer is back.
    if !crate::icons::shell_available() {
        if let Some(hwnd) = state {
            unsafe { ShowWindow(*hwnd, SW_HIDE) };
        }
        return Ok(());
    }
    if panels.is_empty() {
        if let Some(hwnd) = state {
            unsafe { ShowWindow(*hwnd, SW_HIDE) };
        }
        return Ok(());
    }
    // window = bounding box of all panels (screen coords)
    let mut left = i32::MAX;
    let mut top = i32::MAX;
    let mut right = i32::MIN;
    let mut bottom = i32::MIN;
    for p in panels {
        left = left.min(p.rect_screen.0);
        top = top.min(p.rect_screen.1);
        right = right.max(p.rect_screen.2);
        bottom = bottom.max(p.rect_screen.3);
    }
    let width = right - left;
    let height = bottom - top;
    if width <= 0 || height <= 0 {
        return Ok(());
    }

    let hwnd = match state {
        Some(hwnd) => *hwnd,
        None => {
            let hwnd = unsafe { create_window() }?;
            *state = Some(hwnd);
            hwnd
        }
    };

    // paint state for WM_PAINT (window-relative rects)
    {
        let info = PaintInfo {
            origin: (left, top),
            panels: panels
                .iter()
                .map(|p| {
                    (
                        p.rect_screen.0 - left,
                        p.rect_screen.1 - top,
                        p.rect_screen.2 - left,
                        p.rect_screen.3 - top,
                    )
                })
                .collect(),
            titles: panels
                .iter()
                .map(|p| p.show_title.then(|| p.title.clone()))
                .collect(),
        };
        *PAINT_STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(info);
    }

    unsafe {
        SetWindowPos(hwnd, HWND_BOTTOM, left, top, width, height, SWP_NOACTIVATE);
        ShowWindow(hwnd, SW_SHOWNA);
        SetLayeredWindowAttributes(hwnd, 0, ALPHA, 0x02); // LWA_ALPHA

        // region = union of rounded panel rects, relative to the window
        let mut region: windows_sys::Win32::Graphics::Gdi::HRGN = std::ptr::null_mut();
        for p in panels {
            let r = CreateRoundRectRgn(
                p.rect_screen.0 - left,
                p.rect_screen.1 - top,
                p.rect_screen.2 - left,
                p.rect_screen.3 - top,
                RADIUS,
                RADIUS,
            );
            if r.is_null() {
                continue;
            }
            if region.is_null() {
                region = r;
            } else {
                CombineRgn(region, region, r, 2 /* RGN_OR */);
                DeleteObject(r);
            }
        }
        if !region.is_null() {
            // bRedraw=1: the region change itself invalidates and repaints;
            // with 0 the surface could stay unpainted until the next message.
            SetWindowRgn(hwnd, region, 1);
        }
    }
    Ok(())
}

/// Paint from the static paint state, through BeginPaint (validates the
/// update region the system queued for the region change).
unsafe fn paint_from_state(hwnd: HWND, hdc: HDC) {
    let guard = PAINT_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(info) = guard.as_ref() else {
        return;
    };
    // iOS liquid-glass panel: near-white frosted fill + system-blue rim;
    // the whole window's translucency comes from LWA_ALPHA.
    let fill = CreateSolidBrush(247 | 250 << 8 | 255 << 16); // #F7FAFF
    let border = CreateSolidBrush(10 | 132 << 8 | 255 << 16); // iOS system blue
    let face: Vec<u16> = "Segoe UI".encode_utf16().chain(std::iter::once(0)).collect();
    let font = CreateFontW(
        -19,
        0,
        0,
        0,
        600, // FW_SEMIBOLD
        0,
        0,
        0,
        1, // DEFAULT_CHARSET
        0,
        0,
        5, // CLEARTYPE_QUALITY
        0,
        face.as_ptr(),
    );
    let old_font = SelectObject(hdc, font);
    SetBkMode(hdc, 1); // TRANSPARENT
    SetTextColor(hdc, 28 | 28 << 8 | 30 << 16); // #1C1C1E

    for (i, rel) in info.panels.iter().enumerate() {
        let rgn = CreateRoundRectRgn(rel.0, rel.1, rel.2, rel.3, RADIUS, RADIUS);
        if !rgn.is_null() {
            FillRgn(hdc, rgn, fill);
            FrameRgn(hdc, rgn, border, 2, 2);
            DeleteObject(rgn);
        }
        let Some(title) = info.titles.get(i).and_then(|t| t.clone()) else {
            continue; // panel was clipped to the monitor top: no title room
        };
        let mut rc = RECT {
            left: rel.0 + 14,
            top: rel.1 + 10,
            right: rel.2 - 14,
            bottom: rel.1 + 10 + 30,
        };
        let label: Vec<u16> = title.encode_utf16().collect();
        DrawTextW(hdc, label.as_ptr(), label.len() as i32, &mut rc, 0x20 | 0x4); // SINGLELINE | VCENTER
    }
    SelectObject(hdc, old_font);
    DeleteObject(font);
    DeleteObject(fill);
    DeleteObject(border);
}

unsafe fn create_window() -> Result<HWND> {
    static REGISTERED: OnceLock<()> = OnceLock::new();

    let hinstance = GetModuleHandleW(std::ptr::null());
    let class_name: Vec<u16> = CLASS_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    if REGISTERED.set(()).is_ok() {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(boxbg_wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(anyhow!("RegisterClassW(nvdesk_boxbg) failed"));
        }
    }
    let hwnd = CreateWindowExW(
        (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_NOPARENTNOTIFY)
            as WINDOW_EX_STYLE,
        class_name.as_ptr(),
        wide("nvdesk-boxbg").as_ptr(),
        // Created HIDDEN at 1x1: a visible popup without a region/alpha would
        // flash a black rectangle at the top-left before the first layout.
        WS_POPUP,
        0,
        0,
        1,
        1,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        hinstance,
        std::ptr::null(),
    );
    if hwnd.is_null() {
        return Err(anyhow!("CreateWindowExW(nvdesk_boxbg) failed"));
    }
    Ok(hwnd)
}

unsafe extern "system" fn boxbg_wnd_proc(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    if msg == WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        if !hdc.is_null() {
            paint_from_state(hwnd, hdc);
            EndPaint(hwnd, &ps);
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
